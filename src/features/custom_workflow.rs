use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use anyhow::{Result, anyhow, bail};
use serde::{Deserialize, Serialize};

use crate::config::{PointConfig, RectConfig};
use crate::features::command::{CommandEnvelope, CommandPrefix, FeatureCommandMatch};
pub use crate::ui::plan::{
    WorkflowHitSelector, WorkflowMouseButton, WorkflowOperation, WorkflowOrderBy,
    WorkflowPixelStability, WorkflowPoint, WorkflowRect, WorkflowResidency,
};

const MIN_POLL_MS: u64 = 50;

/// AI 工具 `run_custom_workflow` 的 `name` 与清单里流程名/命令词的最大字符数。
///
/// 清单渲染**不得**把流程名/命令词截断（只能折叠空白/控制字符），否则模型照抄
/// 清单里的短名会精确匹配不到原流程——「列得出、调不动」。所以上限放在配置校验
/// 与工具解析共用的这一个常量上，而不是在展示层偷偷截断。
pub(crate) const MAX_WORKFLOW_IDENT_CHARS: usize = 60;

/// 把用户填写的文本折叠成单行：控制字符（含换行/制表符）与清单列分隔符 `｜`
/// 转空格，连续空白压成一个。
///
/// 清单渲染与名称匹配共用同一口径，保证「清单里看到的名字」就是「能匹配上的名字」；
/// `｜` 也要替换，否则流程名里带列分隔符会在清单里伪造出一列。
pub(crate) fn collapse_single_line(text: &str) -> String {
    text.chars()
        .map(|ch| {
            if ch.is_control() || ch == '｜' {
                ' '
            } else {
                ch
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CustomWorkflowConfig {
    pub enabled: bool,
    pub default_threshold: f32,
    pub wait_template_absent_stable_default: bool,
    pub max_hold_key_seconds: u64,
    pub templates: HashMap<String, PathBuf>,
    pub workflows: Vec<CustomWorkflowDefinition>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkflowTimingConfig {
    pub default_timeout_ms: u64,
    pub default_poll_ms: u64,
    pub default_step_wait_ms: u64,
}

impl Default for WorkflowTimingConfig {
    fn default() -> Self {
        Self {
            default_timeout_ms: 5000,
            default_poll_ms: 200,
            default_step_wait_ms: 300,
        }
    }
}

impl WorkflowTimingConfig {
    pub(crate) fn validate(&self) -> Result<()> {
        if self.default_timeout_ms == 0 {
            bail!("timing.workflow.default_timeout_ms 必须大于 0");
        }
        if self.default_poll_ms == 0 {
            bail!("timing.workflow.default_poll_ms 必须大于 0");
        }
        Ok(())
    }
}

impl Default for CustomWorkflowConfig {
    fn default() -> Self {
        // 工作流作为源码内置资源编译进程序，新数据库可直接获得默认命令。
        // 解析失败会由默认配置测试发现，不依赖发布目录中的配置文件。
        serde_norway::from_str(include_str!("defaults/custom_workflows.yaml"))
            .expect("内置 custom_workflows 默认配置必须可解析")
    }
}

impl CustomWorkflowConfig {
    pub(crate) fn validate(&self) -> Result<()> {
        if !self.default_threshold.is_finite() || !(0.0..=1.0).contains(&self.default_threshold) {
            bail!("custom_workflows.default_threshold 必须是 0 到 1 之间的有限小数");
        }
        if self.max_hold_key_seconds == 0 {
            bail!("custom_workflows.max_hold_key_seconds 必须大于 0");
        }
        for workflow in self.workflows.iter().filter(|workflow| workflow.enabled) {
            if workflow.steps.is_empty() {
                bail!("custom workflow has no steps: {}", workflow.name.trim());
            }
            // AI 清单不截断流程名/命令词（截断会造成「列得出、调不动」），所以名称
            // 必须在配置校验时就限制长度，并统一按折叠单行后的结果计长——与清单
            // 展示、工具解析共用同一口径。
            for (field, raw) in workflow.identifiers() {
                let text = collapse_single_line(raw.trim().trim_start_matches('@'));
                let length = text.chars().count();
                if length > MAX_WORKFLOW_IDENT_CHARS {
                    bail!(
                        "自定义工作流「{}」的{}超过 {} 字（当前 {} 字，折叠空白后计）",
                        workflow.name.trim(),
                        field,
                        MAX_WORKFLOW_IDENT_CHARS,
                        length
                    );
                }
            }
            for step in &workflow.steps {
                validate_configured_step(step)?;
            }
            // 脚本第一步行事在**当前界面**上（包装器是 Passthrough：不观测、
            // 不导航）。二级值守时界面停在二级聊天，若首个会发输入的步骤没有
            // 前置驻留保证，按键就会落在完全错位的界面上——这类失败不会报错，
            // 只会表现为"按了没反应"或误触。
            //
            // 这里只告警不拒绝：带驻留步骤是推荐写法（内置工作流都有），
            // 但用户可能有依赖固定界面的既有脚本，硬拒会让升级后配置直接失效。
            if workflow_has_input_before_residency(workflow) {
                log::warn!(
                    "自定义工作流「{}」在第一个界面驻留步骤之前就会发送输入（按键/点击/文本）；\
                     二级值守时界面可能不是脚本预期的界面，建议在开头加一个 `ensure_primary` 或 `ensure_current_hall` 步骤",
                    workflow.name.trim()
                );
            }
        }
        Ok(())
    }
}

/// 首个会发输入的步骤是否出现在任何驻留步骤之前。
///
/// "会发输入" = 除纯等待/条件判定之外的步骤；"驻留步骤" = `ensure_primary` /
/// `ensure_current_hall` / `return_primary`。用于给用户一条可操作的告警，
/// 不参与合法性判定。
fn workflow_has_input_before_residency(workflow: &CustomWorkflowDefinition) -> bool {
    for step in &workflow.steps {
        match step.step_type.trim() {
            "ensure_primary" | "ensure_current_hall" | "return_primary" => return false,
            // 不发输入的步骤：等待、条件、日志之类不改变界面状态。
            "wait" | "sleep" | "log" => continue,
            _ => return true,
        }
    }
    false
}

fn validate_configured_step(step: &CustomWorkflowStep) -> Result<()> {
    let step_type = step.step_type.trim();
    if !supported_step_type(step_type) {
        bail!("unsupported custom workflow step type: {}", step_type);
    }
    if let Some(threshold) = step.threshold
        && (!threshold.is_finite() || !(0.0..=1.0).contains(&threshold))
    {
        bail!("custom workflow step threshold must be between 0 and 1");
    }
    if (step.order_by.is_some() || step.index.is_some())
        && !matches!(step_type, "click_template" | "click_text")
    {
        bail!(
            "自定义流程步骤「{step_type}」不支持 order_by/index；只有 click_template 和 click_text 能选择第几个命中"
        );
    }
    if let Some(order_by) = step.order_by.as_deref() {
        parse_order_by(order_by)?;
    }

    match step_type {
        "key" | "press_key" if configured_text(step.key.as_deref()).is_empty() => {
            bail!("custom workflow step key is empty")
        }
        "hold_key" => {
            if configured_text(step.key.as_deref()).is_empty() {
                bail!("自定义流程按住按键缺少 key");
            }
            if step.hold_seconds_arg == Some(0) {
                bail!("hold_seconds_arg 必须从 1 开始");
            }
        }
        "click" if step.point.is_none() => {
            bail!("custom workflow click step missing point")
        }
        "mouse_button" => {
            parse_mouse_button(configured_text(step.button.as_deref()))?;
        }
        "click_template" | "wait_template" | "wait_template_absent" => {
            if configured_text(step.template.as_deref()).is_empty() {
                bail!("custom workflow template is empty");
            }
            validate_configured_region(step, "custom workflow template step missing region")?;
        }
        "wait_stable" | "wait_pixels_stable" => {
            validate_configured_region(step, "custom workflow wait_stable step missing region")?;
        }
        "click_text" | "wait_text" if configured_step_text(step).is_empty() => {
            bail!("custom workflow text step missing text")
        }
        "click_text" | "wait_text" => {
            validate_configured_region(step, "custom workflow text step missing region")?;
        }
        "paste" | "paste_text" if configured_step_text(step).is_empty() => {
            bail!("custom workflow paste step missing text")
        }
        "send_chat" | "reply" if configured_step_message(step).is_empty() => {
            bail!("custom workflow send_chat step missing message")
        }
        "send_current_chat" if configured_step_message(step).is_empty() => {
            bail!("custom workflow send_current_chat step missing message")
        }
        "send_friend_message" | "friend_reply" if configured_step_message(step).is_empty() => {
            bail!("custom workflow send_friend_message step missing message")
        }
        _ => {}
    }
    Ok(())
}

fn validate_configured_region(step: &CustomWorkflowStep, missing: &str) -> Result<()> {
    let region = step.region.ok_or_else(|| anyhow!(missing.to_string()))?;
    if region.width == 0 || region.height == 0 {
        bail!("custom workflow step region must have positive width and height");
    }
    Ok(())
}

fn configured_text(value: Option<&str>) -> &str {
    value.unwrap_or("").trim()
}

fn configured_step_text(step: &CustomWorkflowStep) -> &str {
    let text = configured_text(step.text.as_deref());
    if text.is_empty() {
        configured_text(step.message.as_deref())
    } else {
        text
    }
}

fn configured_step_message(step: &CustomWorkflowStep) -> &str {
    let message = configured_text(step.message.as_deref());
    if message.is_empty() {
        configured_text(step.text.as_deref())
    } else {
        message
    }
}

/// `order_by` 的合法取值。大小写不敏感，避免用户从别处抄来大写枚举值时报错。
fn parse_order_by(value: &str) -> Result<WorkflowOrderBy> {
    match value.trim().to_ascii_lowercase().as_str() {
        "score" => Ok(WorkflowOrderBy::Score),
        "horizontal" => Ok(WorkflowOrderBy::Horizontal),
        "vertical" => Ok(WorkflowOrderBy::Vertical),
        "area" => Ok(WorkflowOrderBy::Area),
        other => {
            bail!("自定义流程 order_by 只允许 score/horizontal/vertical/area，当前为：{other}")
        }
    }
}

/// 未设置 order_by/index 时返回 None，调用方走原有的单命中路径；
/// 只设置 index 时按 score 排序，保持「最高置信度」是默认基准。
fn workflow_hit_selector(step: &CustomWorkflowStep) -> Result<Option<WorkflowHitSelector>> {
    if step.order_by.is_none() && step.index.is_none() {
        return Ok(None);
    }
    Ok(Some(WorkflowHitSelector {
        order_by: match step.order_by.as_deref() {
            Some(value) => parse_order_by(value)?,
            None => WorkflowOrderBy::Score,
        },
        index: step.index.unwrap_or(0),
    }))
}

fn supported_step_type(step_type: &str) -> bool {
    matches!(
        step_type,
        "sleep"
            | "wait"
            | "key"
            | "press_key"
            | "hold_key"
            | "activate_game"
            | "focus_game"
            | "click"
            | "mouse_button"
            | "click_template"
            | "wait_template"
            | "wait_template_absent"
            | "wait_stable"
            | "wait_pixels_stable"
            | "click_text"
            | "wait_text"
            | "paste"
            | "paste_text"
            | "send_chat"
            | "reply"
            | "send_current_chat"
            | "send_friend_message"
            | "friend_reply"
            | "invite_user"
            | "invite_current_user"
            | "return_primary"
            | "ensure_primary"
            | "ensure_current_hall"
    )
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CustomWorkflowDefinition {
    pub enabled: bool,
    pub name: String,
    /// 给 AI 聊天看的用途说明；空时退回 `name`。
    ///
    /// `name` 往往是用户自定义的简称（如「hold-w」「每日签到」），
    /// 不足以让模型判断什么时候该用；描述与名字分开可保持既有配置完全兼容。
    #[serde(default)]
    pub description: String,
    pub commands: Vec<String>,
    pub allow_args: bool,
    pub message_types: Vec<String>,
    pub confirm_before_run: bool,
    pub confirm_message: String,
    pub confirm_message_types: Vec<String>,
    pub confirm_timeout_ms: Option<u64>,
    pub confirm_poll_ms: Option<u64>,
    pub steps: Vec<CustomWorkflowStep>,
    pub success_message: String,
}

impl CustomWorkflowDefinition {
    /// 供 AI 清单展示与调用的标识符：流程名（若有）与各命令词。
    ///
    /// 流程名为空时清单用首个命令词代替，因此这里不把空名字算作标识符。
    fn identifiers(&self) -> Vec<(&'static str, &str)> {
        let mut out = Vec::new();
        if !self.name.trim().is_empty() {
            out.push(("流程名", self.name.as_str()));
        }
        for command in &self.commands {
            out.push(("命令词", command.as_str()));
        }
        out
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CustomWorkflowStep {
    #[serde(rename = "type")]
    pub step_type: String,
    pub template: Option<String>,
    pub region: Option<RectConfig>,
    pub point: Option<PointConfig>,
    pub click_offset: Option<PointConfig>,
    pub key: Option<String>,
    pub button: Option<String>,
    pub target: Option<String>,
    pub text: Option<String>,
    pub message: Option<String>,
    pub threshold: Option<f32>,
    pub timeout_ms: Option<u64>,
    pub poll_ms: Option<u64>,
    pub wait_ms: Option<u64>,
    pub hold_seconds_arg: Option<usize>,
    pub stable_after_absent: Option<bool>,
    /// 多个识别命中时的排序方式：score / horizontal / vertical / area。
    /// 仅 click_template / click_text 支持；留空时保持「唯/首个命中」的原有行为。
    pub order_by: Option<String>,
    /// 排序后取第几个命中，0 为第一个，负数从末尾数；默认 0。
    pub index: Option<i64>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct CustomWorkflowCommand {
    pub name: String,
    pub workflow: String,
    pub args: String,
}

impl CustomWorkflowCommand {
    pub fn lock_identity(&self) -> WorkflowLockIdentity {
        WorkflowLockIdentity {
            workflow: crate::features::chat_text::command_identity(&self.workflow),
            args: crate::features::chat_text::command_identity(&self.args),
        }
    }

    pub fn lock_key(&self) -> String {
        let identity = self.lock_identity();
        format!("custom_workflow:{}:{}", identity.workflow, identity.args)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkflowLockIdentity {
    pub workflow: String,
    pub args: String,
}

pub type CustomWorkflowMatch = FeatureCommandMatch<CustomWorkflowCommand>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CustomWorkflowInvocation {
    pub command: CustomWorkflowCommand,
    /// 命令主语（身份键）：私聊下可能是 UID 或备注串，只用于身份与投递定位。
    pub username: String,
    /// 渲染用的玩家名（软件显示名 → 真实昵称），由组合层填充；为空时退回主语。
    pub actor_display: String,
    pub message_type: String,
    pub user_command: String,
    /// AI 聊天发起时的原始选择（目标、参数、当时允许的开放范围）。
    ///
    /// 普通聊天/远程触发为 `None`，`prepare` 按 `command.workflow` 解析；
    /// AI 触发为 `Some`，`prepare` 用与 `ai_prepare` **同一个**解析函数重新选中
    /// 同一条流程定义——不能再用 `find_workflow` 按列表顺序模糊匹配，否则
    /// 校验的是 A、执行的可能是更靠前、同名/同命令词的 B（可绕过开放范围）。
    pub ai: Option<AiWorkflowSelection>,
}

/// AI 聊天调用自定义流程时用于执行前复核的选择快照。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AiWorkflowSelection {
    /// 模型给出的流程名或命令词原文（已 trim）。
    pub target: String,
    /// 模型给出的参数原文（已 trim，空串表示无参数）。
    pub args: String,
    /// 调用时按提问者身份算出的允许开放范围（执行前仍按实时配置复核）。
    pub allowed: Vec<WorkflowAudience>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CustomWorkflowSummary {
    pub name: String,
    pub commands: Vec<String>,
    pub allow_args: bool,
    pub confirm_before_run: bool,
}

/// 流程对 AI 聊天提问者的开放范围；由 `message_types` 决定。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkflowAudience {
    /// 所有大厅成员可用：`message_types` 为空或包含 `blue`。
    Everyone,
    /// 仅好友及以上可用：`message_types` 只声明了 `pink`。
    FriendOnly,
}

/// 给 AI 聊天拼进提示词的流程条目（只取启用中的流程）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AiWorkflowCatalogEntry {
    pub name: String,
    /// 用于提示词的说明：`description` 非空用描述，否则退回 `name`。
    pub description: String,
    pub commands: Vec<String>,
    pub allow_args: bool,
    pub confirm_before_run: bool,
    pub audience: WorkflowAudience,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WorkflowDefaults {
    pub default_timeout_ms: u64,
    pub default_poll_ms: u64,
    pub default_step_wait_ms: u64,
    pub decision_timeout_ms: u64,
    pub decision_poll_ms: u64,
    pub after_activate_ms: u64,
    pub clipboard_hold_ms: u64,
    pub stability_mean_threshold: f32,
    pub stability_changed_ratio_threshold: f32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FreshMessageOutcome {
    Message(String),
    Timeout,
    Stopped,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkflowCompletion {
    Completed,
    Cancelled,
}

pub trait CustomWorkflowExecutionPort {
    fn send_hall(&mut self, message: &str) -> Result<()>;

    fn wait_for_fresh_message(
        &mut self,
        confirmation: &WorkflowConfirmation,
        accepts_text: fn(&str) -> bool,
    ) -> Result<FreshMessageOutcome>;

    fn execute_action_plan(
        &mut self,
        workflow: &str,
        operations: Vec<WorkflowOperation>,
    ) -> Result<()>;

    fn execute_capability(&mut self, workflow: &str, capability: WorkflowCapability) -> Result<()>;
}

#[derive(Clone, Debug)]
pub struct CustomWorkflowService {
    config: Arc<RwLock<CustomWorkflowConfig>>,
    defaults: WorkflowDefaults,
}

impl CustomWorkflowService {
    #[cfg(test)]
    pub fn new(config: CustomWorkflowConfig, defaults: WorkflowDefaults) -> Self {
        Self {
            config: Arc::new(RwLock::new(config)),
            defaults,
        }
    }

    pub(crate) fn with_live_config(
        config: Arc<RwLock<CustomWorkflowConfig>>,
        defaults: WorkflowDefaults,
    ) -> Self {
        Self { config, defaults }
    }

    fn config(&self) -> std::sync::RwLockReadGuard<'_, CustomWorkflowConfig> {
        self.config
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn claims_chat(&self, envelope: &CommandEnvelope) -> bool {
        let config = self.config();
        if !config.enabled || envelope.prefix() != CommandPrefix::At {
            return false;
        }
        find_command_workflow(&config, envelope.command_text(), envelope.message_type()).is_some()
    }

    pub fn parse_chat(&self, envelope: &CommandEnvelope) -> Option<CustomWorkflowMatch> {
        let config = self.config();
        if !config.enabled || envelope.prefix() != CommandPrefix::At {
            return None;
        }
        let (workflow, matched, args) =
            find_command_workflow(&config, envelope.command_text(), envelope.message_type())?;
        let workflow_name = workflow_name(workflow, matched);
        Some(FeatureCommandMatch::new(
            matched,
            joined_command(matched, &args),
            CustomWorkflowCommand {
                name: matched.to_string(),
                workflow: workflow_name,
                args,
            },
        ))
    }

    pub fn list(&self) -> Vec<CustomWorkflowSummary> {
        self.config()
            .workflows
            .iter()
            .filter(|workflow| workflow.enabled)
            .filter_map(|workflow| {
                let name = if workflow.name.trim().is_empty() {
                    workflow.commands.first()?.trim()
                } else {
                    workflow.name.trim()
                };
                Some(CustomWorkflowSummary {
                    name: name.to_string(),
                    commands: workflow.commands.clone(),
                    allow_args: workflow.allow_args,
                    confirm_before_run: workflow.confirm_before_run,
                })
            })
            .collect()
    }

    /// AI 聊天用：列出启用中的流程及其对提问者的开放范围。
    ///
    /// `message_types` 的语义沿用聊天触发：空=不限，`blue`=大厅（大家都能用），
    /// `pink`=仅好友私聊；因此只声明 `pink` 的流程标记为 [`WorkflowAudience::FriendOnly`]。
    /// 同时声明 `blue` 与 `pink` 的按最宽松的 `Everyone` 处理。
    pub fn ai_catalog(&self) -> Vec<AiWorkflowCatalogEntry> {
        let config = self.config();
        if !config.enabled {
            return Vec::new();
        }
        config
            .workflows
            .iter()
            .filter(|workflow| workflow.enabled)
            .filter_map(|workflow| {
                let name = if workflow.name.trim().is_empty() {
                    workflow.commands.first()?.trim().to_string()
                } else {
                    workflow.name.trim().to_string()
                };
                if name.is_empty() {
                    return None;
                }
                let description = workflow.description.trim();
                let description = if description.is_empty() {
                    name.clone()
                } else {
                    description.to_string()
                };
                let audience = workflow_audience(workflow)?;
                Some(AiWorkflowCatalogEntry {
                    name,
                    description,
                    commands: workflow.commands.clone(),
                    allow_args: workflow.allow_args,
                    confirm_before_run: workflow.confirm_before_run,
                    audience,
                })
            })
            .collect()
    }

    /// AI 聊天用：按流程名或命令词解析并校验一次调用。
    ///
    /// `allowed` 由调用方按提问者身份算出，这里同时复核流程的开放范围，
    /// 防止模型绕过尾部清单去调用仅好友/未启用的流程。
    /// 多个流程共用同一命令词时按调用形态消歧（与聊天触发
    /// [`find_command_workflow`] 的口径对齐）：
    /// - 传了参数 → 只能落在 `allow_args` 的流程（例：命令词「签到」空参数走
    ///   无参流程、带参数走带参流程）；调用方已在 `allowed` 里限定了提问者
    ///   范围，这里只在允许范围内的流程中选；
    /// - 都没参数或都带参数 → 必须用清单里的**流程名**调用，同名歧义直接拒绝，
    ///   不让模型随便挑一条执行（例如两条流程都叫「签到」）。
    pub fn ai_prepare(
        &self,
        target: &str,
        args: &str,
        allowed: &[WorkflowAudience],
    ) -> Result<CustomWorkflowMatch> {
        let config = self.config();
        if !config.enabled {
            bail!("自定义工作流未启用");
        }
        let target = target.trim();
        if target.is_empty() {
            bail!("流程名不能为空");
        }
        let args = args.trim();
        let workflow = find_ai_workflow(&config, target, args, allowed)?
            .ok_or_else(|| anyhow!("自定义工作流不存在或未启用"))?;
        if workflow.steps.is_empty() {
            bail!("自定义工作流没有步骤");
        }
        // 「不存在」与「无权」必须同一句文案：单独说「无权」会向非好友泄露
        // 仅好友可用（pink）的流程存在。
        let audience =
            workflow_audience(workflow).ok_or_else(|| anyhow!("自定义工作流不存在或未启用"))?;
        if !allowed.contains(&audience) {
            bail!("自定义工作流不存在或未启用");
        }
        if !workflow.allow_args && !args.is_empty() {
            bail!("该自定义工作流不允许参数");
        }
        let command_name = workflow
            .commands
            .first()
            .map(|command| command.trim().trim_start_matches('@'))
            .filter(|command| !command.is_empty())
            .unwrap_or(target)
            .to_string();
        let workflow_name = workflow_name(workflow, &command_name);
        let raw = joined_command(&command_name, args);
        Ok(FeatureCommandMatch::new(
            command_name.clone(),
            raw,
            CustomWorkflowCommand {
                name: command_name,
                workflow: workflow_name,
                args: args.to_string(),
            },
        ))
    }

    pub fn prepare_remote(&self, name: &str, args: &str) -> Result<CustomWorkflowMatch> {
        let config = self.config();
        if !config.enabled {
            bail!("自定义工作流未启用");
        }
        let name = name.trim();
        if name.is_empty() {
            bail!("name 不能为空");
        }
        let args = args.trim();
        let workflow =
            find_workflow(&config, name).ok_or_else(|| anyhow!("自定义工作流不存在或未启用"))?;
        if !workflow.allow_args && !args.is_empty() {
            bail!("该自定义工作流不允许参数");
        }
        let command_name = workflow
            .commands
            .first()
            .map(|command| command.trim().trim_start_matches('@'))
            .filter(|command| !command.is_empty())
            .unwrap_or(name)
            .to_string();
        let workflow_name = workflow_name(workflow, &command_name);
        let raw = joined_command(&command_name, args);
        Ok(FeatureCommandMatch::new(
            command_name.clone(),
            raw,
            CustomWorkflowCommand {
                name: command_name,
                workflow: workflow_name,
                args: args.to_string(),
            },
        ))
    }

    pub fn execute(
        &self,
        invocation: &CustomWorkflowInvocation,
        port: &mut dyn CustomWorkflowExecutionPort,
    ) -> Result<WorkflowCompletion> {
        let plan = self.prepare(invocation)?;
        log::info!(
            "开始执行自定义流程「{}」，共 {} 个步骤",
            plan.workflow,
            plan.steps.len()
        );
        if let Some(confirmation) = &plan.confirmation {
            port.send_hall(&confirmation.message)?;
            let decision =
                match port.wait_for_fresh_message(confirmation, is_confirmation_message)? {
                    FreshMessageOutcome::Message(message) => parse_confirmation(&message),
                    FreshMessageOutcome::Timeout => {
                        port.send_hall(
                            &crate::features::reply_template::render(
                                &crate::features::reply_template::moderation::MODERATION[3],
                                None,
                                &crate::features::reply_template::ReplyVars::new(),
                            )
                            .text,
                        )?;
                        None
                    }
                    FreshMessageOutcome::Stopped => None,
                };
            if decision != Some(WorkflowConfirmationDecision::Confirm) {
                log::info!("自定义流程「{}」已被取消", plan.workflow);
                return Ok(WorkflowCompletion::Cancelled);
            }
        }

        let step_count = plan.steps.len();
        for (index, step) in plan.steps.into_iter().enumerate() {
            match step {
                WorkflowPlanStep::ActionPlan(operations) => {
                    log::info!(
                        "自定义流程第 {}/{} 步：执行 {} 个机械操作",
                        index + 1,
                        step_count,
                        operations.len()
                    );
                    port.execute_action_plan(&plan.workflow, operations)?;
                }
                WorkflowPlanStep::Capability(capability) => {
                    log::info!(
                        "自定义流程第 {}/{} 步：执行「{}」",
                        index + 1,
                        step_count,
                        capability_label(&capability)
                    );
                    port.execute_capability(&plan.workflow, capability)?;
                }
            }
        }
        if let Some(message) = plan.success_message {
            port.send_hall(&message)?;
        }
        Ok(WorkflowCompletion::Completed)
    }

    fn prepare(&self, invocation: &CustomWorkflowInvocation) -> Result<WorkflowPlan> {
        let config = self.config();
        // 命令入队后、执行前可能通过热重载关掉总开关：执行入口必须复检，
        // 否则 `custom_workflows.enabled = false` 会在在途任务上被绕过。
        if !config.enabled {
            bail!("自定义工作流未启用");
        }
        let (workflow, plan_workflow) = match &invocation.ai {
            // AI 触发：复用与 `ai_prepare` 完全相同的选择函数重新选中同一条流程，
            // 不能在 `prepare` 里改用 `find_workflow` 按列表顺序模糊匹配——那会让
            // 「校验的 A」与「执行的 B」不是同一条（例如 A 的流程名恰好是更靠前
            // 的 B 的命令词，或 A 的流程名为空退回命令词时），从而绕过开放范围与
            // allow_args 复核。这里同时按实时配置重新复核开放范围与参数。
            Some(selection) => {
                let not_found =
                    || anyhow!("custom workflow not found: {}", invocation.command.workflow);
                let workflow = find_ai_workflow(
                    &config,
                    &selection.target,
                    &selection.args,
                    &selection.allowed,
                )?
                .ok_or_else(not_found)?;
                let audience = workflow_audience(workflow).ok_or_else(not_found)?;
                if !selection.allowed.contains(&audience) {
                    bail!("自定义工作流不存在或未启用");
                }
                if !workflow.allow_args && !selection.args.trim().is_empty() {
                    bail!("该自定义工作流不允许参数");
                }
                let command_name = workflow
                    .commands
                    .first()
                    .map(|command| command.trim().trim_start_matches('@'))
                    .filter(|command| !command.is_empty())
                    .unwrap_or(selection.target.as_str());
                let resolved = workflow_name(workflow, command_name);
                if resolved != invocation.command.workflow {
                    // ai_prepare 与 execute 之间配置被热更新替换了选中的流程：
                    // 不能默默执行另一条，必须拒绝让玩家重试。
                    bail!("自定义流程配置已变化，请重新发起");
                }
                (workflow, resolved)
            }
            None => {
                let workflow =
                    find_workflow(&config, &invocation.command.workflow).ok_or_else(|| {
                        anyhow!("custom workflow not found: {}", invocation.command.workflow)
                    })?;
                (workflow, invocation.command.workflow.clone())
            }
        };
        if workflow.steps.is_empty() {
            bail!("custom workflow has no steps: {}", plan_workflow);
        }

        let context = WorkflowContext::new(invocation);
        let confirmation = workflow
            .confirm_before_run
            .then(|| self.prepare_confirmation(workflow, &context));
        let mut steps = Vec::with_capacity(workflow.steps.len().saturating_mul(2));
        for step in &workflow.steps {
            steps.push(self.prepare_step(&config, step, &context)?);
            if !step_consumes_wait(step, config.wait_template_absent_stable_default) {
                let wait_ms = step.wait_ms.unwrap_or(self.defaults.default_step_wait_ms);
                if wait_ms > 0 {
                    steps.push(PreparedWorkflowStep::Mechanical(WorkflowOperation::Wait {
                        duration_ms: wait_ms,
                    }));
                }
            }
        }
        let success_message = workflow.success_message.trim();
        let success_message =
            (!success_message.is_empty()).then(|| context.render(success_message));

        Ok(WorkflowPlan {
            workflow: plan_workflow,
            confirmation,
            steps: compile_plan_steps(steps),
            success_message,
        })
    }

    fn prepare_confirmation(
        &self,
        workflow: &CustomWorkflowDefinition,
        context: &WorkflowContext,
    ) -> WorkflowConfirmation {
        let message = if workflow.confirm_message.trim().is_empty() {
            format!(
                "{} 请求执行 {},@确认@跳过",
                context.display_name(),
                context.command
            )
        } else {
            context.render(workflow.confirm_message.trim())
        };
        WorkflowConfirmation {
            message,
            message_types: workflow.confirm_message_types.clone(),
            timeout_ms: workflow
                .confirm_timeout_ms
                .unwrap_or(self.defaults.decision_timeout_ms),
            poll_ms: workflow
                .confirm_poll_ms
                .unwrap_or(self.defaults.decision_poll_ms)
                .max(MIN_POLL_MS),
        }
    }

    fn prepare_step(
        &self,
        config: &CustomWorkflowConfig,
        step: &CustomWorkflowStep,
        context: &WorkflowContext,
    ) -> Result<PreparedWorkflowStep> {
        match step.step_type.trim() {
            "sleep" | "wait" => Ok(PreparedWorkflowStep::Mechanical(WorkflowOperation::Wait {
                duration_ms: step
                    .wait_ms
                    .or(step.timeout_ms)
                    .unwrap_or(self.defaults.default_step_wait_ms),
            })),
            "key" | "press_key" => {
                let key = context.render(step.key.as_deref().unwrap_or("").trim());
                if key.trim().is_empty() {
                    bail!("custom workflow step key is empty");
                }
                Ok(PreparedWorkflowStep::Mechanical(
                    WorkflowOperation::PressKey { key },
                ))
            }
            "hold_key" => {
                let key = context.render(step.key.as_deref().unwrap_or("").trim());
                if key.trim().is_empty() {
                    bail!("自定义流程按住按键缺少 key");
                }
                Ok(PreparedWorkflowStep::Mechanical(
                    WorkflowOperation::HoldKey {
                        key,
                        duration_seconds: custom_hold_key_seconds(
                            step,
                            context,
                            config.max_hold_key_seconds,
                        )?,
                    },
                ))
            }
            "activate_game" => Ok(PreparedWorkflowStep::Mechanical(
                WorkflowOperation::ActivateGame {
                    after_activate_ms: self.defaults.after_activate_ms,
                },
            )),
            "focus_game" => Ok(PreparedWorkflowStep::Mechanical(
                WorkflowOperation::FocusGame {
                    after_activate_ms: self.defaults.after_activate_ms,
                },
            )),
            "click" => Ok(PreparedWorkflowStep::Mechanical(
                WorkflowOperation::ClickPoint {
                    point: step
                        .point
                        .ok_or_else(|| anyhow!("custom workflow click step missing point"))?
                        .into(),
                },
            )),
            "mouse_button" => Ok(PreparedWorkflowStep::Mechanical(
                WorkflowOperation::ClickMouseButton {
                    button: parse_mouse_button(configured_text(step.button.as_deref()))?,
                },
            )),
            "click_template" => self.prepare_template_step(config, step, context, true),
            "wait_template" => self.prepare_template_step(config, step, context, false),
            "wait_template_absent" => self.prepare_template_absent_step(config, step, context),
            "wait_stable" | "wait_pixels_stable" => {
                let region =
                    required_region(step, "custom workflow wait_stable step missing region")?;
                let timeout_ms = step
                    .timeout_ms
                    .or(step.wait_ms)
                    .unwrap_or(self.defaults.default_timeout_ms);
                Ok(PreparedWorkflowStep::Mechanical(
                    WorkflowOperation::WaitPixelsStable {
                        region,
                        poll_ms: resolved_poll_ms(step, self.defaults.default_poll_ms),
                        stability: self.pixel_stability(timeout_ms),
                    },
                ))
            }
            "click_text" => self.prepare_text_step(step, context, true),
            "wait_text" => self.prepare_text_step(step, context, false),
            "paste" | "paste_text" => {
                let text = custom_step_text(step, context);
                if text.is_empty() {
                    bail!("custom workflow paste step missing text");
                }
                Ok(PreparedWorkflowStep::Mechanical(
                    WorkflowOperation::PasteText {
                        text,
                        clipboard_hold_ms: self.defaults.clipboard_hold_ms,
                    },
                ))
            }
            "send_chat" | "reply" => {
                let message = custom_step_message(step, context);
                if message.is_empty() {
                    bail!("custom workflow send_chat step missing message");
                }
                Ok(PreparedWorkflowStep::Capability(
                    WorkflowCapability::SendHall { message },
                ))
            }
            "send_current_chat" => {
                let message = custom_step_message(step, context);
                if message.is_empty() {
                    bail!("custom workflow send_current_chat step missing message");
                }
                Ok(PreparedWorkflowStep::Capability(
                    WorkflowCapability::SendCurrentChat { message },
                ))
            }
            "send_friend_message" | "friend_reply" => {
                let message = custom_step_message(step, context);
                if message.is_empty() {
                    bail!("custom workflow send_friend_message step missing message");
                }
                let target = custom_step_target(step, context);
                if target.is_empty() {
                    bail!("custom workflow send_friend_message step missing target");
                }
                Ok(PreparedWorkflowStep::Capability(
                    WorkflowCapability::SendFriendMessage { target, message },
                ))
            }
            "invite_user" | "invite_current_user" => {
                let target = custom_step_target(step, context);
                if target.is_empty() {
                    bail!("custom workflow invite step missing target");
                }
                Ok(PreparedWorkflowStep::Capability(
                    WorkflowCapability::InviteUser { target },
                ))
            }
            "ensure_primary" => Ok(PreparedWorkflowStep::Mechanical(
                WorkflowOperation::EnsureResidency {
                    target: WorkflowResidency::Primary,
                },
            )),
            "return_primary" => Ok(PreparedWorkflowStep::Mechanical(
                WorkflowOperation::ReturnListenerResidency,
            )),
            "ensure_current_hall" => Ok(PreparedWorkflowStep::Mechanical(
                WorkflowOperation::EnsureResidency {
                    target: WorkflowResidency::SecondaryCurrentHall,
                },
            )),
            other => bail!("unsupported custom workflow step type: {}", other),
        }
    }

    fn prepare_template_step(
        &self,
        config: &CustomWorkflowConfig,
        step: &CustomWorkflowStep,
        context: &WorkflowContext,
        click: bool,
    ) -> Result<PreparedWorkflowStep> {
        let template = self.resolve_template(config, step, context)?;
        let region = required_region(step, "custom workflow template step missing region")?;
        let threshold = step.threshold.unwrap_or(config.default_threshold);
        let timeout_ms = step.timeout_ms.unwrap_or(self.defaults.default_timeout_ms);
        let poll_ms = resolved_poll_ms(step, self.defaults.default_poll_ms);
        if click {
            Ok(PreparedWorkflowStep::Mechanical(
                WorkflowOperation::ClickTemplate {
                    template,
                    region,
                    threshold,
                    timeout_ms,
                    poll_ms,
                    offset: step.click_offset.unwrap_or(PointConfig::new(0, 0)).into(),
                    selector: workflow_hit_selector(step)?,
                },
            ))
        } else {
            Ok(PreparedWorkflowStep::Mechanical(
                WorkflowOperation::WaitTemplate {
                    template,
                    region,
                    threshold,
                    timeout_ms,
                    poll_ms,
                },
            ))
        }
    }

    fn prepare_template_absent_step(
        &self,
        config: &CustomWorkflowConfig,
        step: &CustomWorkflowStep,
        context: &WorkflowContext,
    ) -> Result<PreparedWorkflowStep> {
        let template = self.resolve_template(config, step, context)?;
        let region = required_region(step, "custom workflow template step missing region")?;
        let poll_ms = resolved_poll_ms(step, self.defaults.default_poll_ms);
        let stable_after_absent = step
            .stable_after_absent
            .unwrap_or(config.wait_template_absent_stable_default);
        let stability = stable_after_absent.then(|| {
            self.pixel_stability(
                step.wait_ms
                    .unwrap_or(self.defaults.default_step_wait_ms)
                    .max(poll_ms),
            )
        });
        Ok(PreparedWorkflowStep::Mechanical(
            WorkflowOperation::WaitTemplateAbsent {
                template,
                region,
                threshold: step.threshold.unwrap_or(config.default_threshold),
                timeout_ms: step.timeout_ms.unwrap_or(self.defaults.default_timeout_ms),
                poll_ms,
                stability,
            },
        ))
    }

    fn prepare_text_step(
        &self,
        step: &CustomWorkflowStep,
        context: &WorkflowContext,
        click: bool,
    ) -> Result<PreparedWorkflowStep> {
        let expected = custom_step_text(step, context);
        if expected.is_empty() {
            bail!("custom workflow text step missing text");
        }
        let region = required_region(step, "custom workflow text step missing region")?;
        let timeout_ms = step.timeout_ms.unwrap_or(self.defaults.default_timeout_ms);
        let poll_ms = resolved_poll_ms(step, self.defaults.default_poll_ms);
        if click {
            Ok(PreparedWorkflowStep::Mechanical(
                WorkflowOperation::ClickText {
                    expected,
                    region,
                    timeout_ms,
                    poll_ms,
                    offset: step.click_offset.unwrap_or(PointConfig::new(0, 0)).into(),
                    selector: workflow_hit_selector(step)?,
                },
            ))
        } else {
            Ok(PreparedWorkflowStep::Mechanical(
                WorkflowOperation::WaitText {
                    expected,
                    region,
                    timeout_ms,
                    poll_ms,
                },
            ))
        }
    }

    fn resolve_template(
        &self,
        config: &CustomWorkflowConfig,
        step: &CustomWorkflowStep,
        context: &WorkflowContext,
    ) -> Result<PathBuf> {
        let name = context.render(step.template.as_deref().unwrap_or("").trim());
        template_path(config, &name)
    }

    fn pixel_stability(&self, timeout_ms: u64) -> WorkflowPixelStability {
        WorkflowPixelStability {
            timeout_ms,
            mean_threshold: self.defaults.stability_mean_threshold,
            changed_ratio_threshold: self.defaults.stability_changed_ratio_threshold,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
struct WorkflowPlan {
    workflow: String,
    confirmation: Option<WorkflowConfirmation>,
    steps: Vec<WorkflowPlanStep>,
    success_message: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
enum PreparedWorkflowStep {
    Mechanical(WorkflowOperation),
    Capability(WorkflowCapability),
}

#[derive(Clone, Debug, PartialEq)]
enum WorkflowPlanStep {
    ActionPlan(Vec<WorkflowOperation>),
    Capability(WorkflowCapability),
}

fn compile_plan_steps(steps: Vec<PreparedWorkflowStep>) -> Vec<WorkflowPlanStep> {
    let mut compiled = Vec::new();
    let mut operations = Vec::new();
    for step in steps {
        match step {
            PreparedWorkflowStep::Mechanical(operation) => operations.push(operation),
            PreparedWorkflowStep::Capability(capability) => {
                if !operations.is_empty() {
                    compiled.push(WorkflowPlanStep::ActionPlan(std::mem::take(
                        &mut operations,
                    )));
                }
                compiled.push(WorkflowPlanStep::Capability(capability));
            }
        }
    }
    if !operations.is_empty() {
        compiled.push(WorkflowPlanStep::ActionPlan(operations));
    }
    compiled
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct WorkflowContext {
    workflow: String,
    command: String,
    args: String,
    argv: Vec<String>,
    username: String,
    display: String,
    message_type: String,
    user_command: String,
}

impl WorkflowContext {
    /// 渲染用玩家名：优先软件显示名，没有才退回命令主语。
    ///
    /// 命令主语在外部聊天源的私聊里是 UID，OCR 私聊里是备注串，
    /// 直接渲染会把内部键或随机备注念到大厅。
    ///
    /// **只用于渲染文案，绝不当好友搜索目标**（见 [Self::searchable_name]）。
    fn display_name(&self) -> &str {
        let display = self.display.trim();
        if display.is_empty() {
            self.username.trim()
        } else {
            display
        }
    }

    /// 缺省好友搜索目标：**可搜索候选名**（备注串优先 → 真实昵称）。
    ///
    /// `identity-name-display-and-permission.md:116` 写死「软件显示名（display_name）
    /// **不会出现在游戏里**，因此永远不参与搜索」、`:130`「绝不当搜索候选」。
    /// 好友列表上能出现的只有两个名字：我给对方设的**备注串**（= 屏幕显示名），
    /// 以及没有备注时显示的**真实昵称**。
    ///
    /// 这两个名字在本模块能拿到的只有两处：
    /// - `username`（命令主语）：OCR 路径就是**备注串**，最优先；
    /// - `actor_display`：组合层填的是「软件显示名 → 真实昵称」，所以它只在
    ///   软件显示名为空（自动注册身份的常见形态）时才等于真实昵称。
    ///
    /// 因此顺序是：主语可搜索 → 主语；主语是内部键（UID/UUID）→ 退回 `actor_display`
    /// （此时可能是真实昵称，也可能是用户手填的软件显示名，属已知残余，见报告）。
    /// 两者都不可用时返回空串，由调用方报错，**绝不拿内部键去搜索**——
    /// 旧实现无条件返回 `display_name()`，软件显示名被当成搜索目标，屏幕上根本不存在。
    fn searchable_name(&self) -> &str {
        let username = self.username.trim();
        if !username.is_empty()
            && !crate::features::identity::IdentityAccess::looks_like_internal_key(username)
        {
            return username;
        }
        let display = self.display.trim();
        if !display.is_empty()
            && !crate::features::identity::IdentityAccess::looks_like_internal_key(display)
        {
            return display;
        }
        ""
    }

    fn new(invocation: &CustomWorkflowInvocation) -> Self {
        Self {
            workflow: invocation.command.workflow.clone(),
            command: invocation.command.name.clone(),
            args: invocation.command.args.clone(),
            argv: invocation
                .command
                .args
                .split_whitespace()
                .map(str::to_string)
                .collect(),
            username: invocation.username.clone(),
            display: invocation.actor_display.clone(),
            message_type: invocation.message_type.clone(),
            user_command: invocation.user_command.clone(),
        }
    }

    fn render(&self, text: &str) -> String {
        render_workflow_text(text, self)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkflowConfirmation {
    pub message: String,
    pub message_types: Vec<String>,
    pub timeout_ms: u64,
    pub poll_ms: u64,
}

impl WorkflowConfirmation {
    pub fn accepts_message_type(&self, message_type: &str) -> bool {
        self.message_types.is_empty()
            || self
                .message_types
                .iter()
                .any(|item| item.eq_ignore_ascii_case(message_type))
    }

    pub fn requires_multiple_conversations(&self) -> bool {
        self.accepts_message_type("pink")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WorkflowConfirmationDecision {
    Confirm,
    Skip,
}

impl From<PointConfig> for WorkflowPoint {
    fn from(value: PointConfig) -> Self {
        Self {
            x: value.x,
            y: value.y,
        }
    }
}

impl From<RectConfig> for WorkflowRect {
    fn from(value: RectConfig) -> Self {
        Self {
            x: value.x,
            y: value.y,
            width: value.width,
            height: value.height,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum WorkflowCapability {
    SendHall { message: String },
    SendCurrentChat { message: String },
    SendFriendMessage { target: String, message: String },
    InviteUser { target: String },
}

fn is_confirmation_message(text: &str) -> bool {
    parse_confirmation(text).is_some()
}

#[cfg(test)]
fn operation_label(operation: &WorkflowOperation) -> &'static str {
    match operation {
        WorkflowOperation::Wait { .. } => "wait",
        WorkflowOperation::PressKey { .. } => "press_key",
        WorkflowOperation::HoldKey { .. } => "hold_key",
        WorkflowOperation::ActivateGame { .. } => "activate_game",
        WorkflowOperation::FocusGame { .. } => "focus_game",
        WorkflowOperation::EnsureResidency { .. } => "ensure_residency",
        WorkflowOperation::ReturnListenerResidency => "return_listener_residency",
        WorkflowOperation::ClickPoint { .. } => "click",
        WorkflowOperation::ClickMouseButton { .. } => "mouse_button",
        WorkflowOperation::WaitTemplate { .. } => "wait_template",
        WorkflowOperation::ClickTemplate { .. } => "click_template",
        WorkflowOperation::WaitTemplateAbsent { .. } => "wait_template_absent",
        WorkflowOperation::WaitPixelsStable { .. } => "wait_pixels_stable",
        WorkflowOperation::WaitText { .. } => "wait_text",
        WorkflowOperation::ClickText { .. } => "click_text",
        WorkflowOperation::PasteText { .. } => "paste_text",
    }
}

fn capability_label(capability: &WorkflowCapability) -> &'static str {
    match capability {
        WorkflowCapability::SendHall { .. } => "send_chat",
        WorkflowCapability::SendCurrentChat { .. } => "send_current_chat",
        WorkflowCapability::SendFriendMessage { .. } => "send_friend_message",
        WorkflowCapability::InviteUser { .. } => "invite_user",
    }
}

fn find_workflow<'a>(
    config: &'a CustomWorkflowConfig,
    name: &str,
) -> Option<&'a CustomWorkflowDefinition> {
    let target = normalize_name(name);
    config
        .workflows
        .iter()
        .find(|workflow| workflow.enabled && workflow_matches_name(workflow, &target))
}

/// `ai_prepare` 的流程选择：按名称/命令词命中后，在提问者可见范围内消歧。
///
/// `Ok(None)` = 未命中；`Err` = 命中多个同名流程且无法按参数消歧，必须让
/// 模型改用清单里的流程名（而不是默认取第一条——那会把带参数的流程调用
/// 错误地落到排在前面、恰好 `allow_args=false` 的流程上）。
fn find_ai_workflow<'a>(
    config: &'a CustomWorkflowConfig,
    name: &str,
    args: &str,
    allowed: &[WorkflowAudience],
) -> Result<Option<&'a CustomWorkflowDefinition>> {
    let target = normalize_name(name);
    // 流程名唯一：先按流程名精确命中，命中即定，不参与命令词消歧。
    if let Some(workflow) = config
        .workflows
        .iter()
        .find(|workflow| workflow.enabled && normalize_name(&workflow.name) == target)
    {
        return Ok(Some(workflow));
    }
    let mut candidates: Vec<&CustomWorkflowDefinition> = config
        .workflows
        .iter()
        .filter(|workflow| workflow.enabled)
        .filter(|workflow| {
            workflow
                .commands
                .iter()
                .any(|command| normalize_name(command.trim().trim_start_matches('@')) == target)
        })
        .filter(|workflow| {
            workflow_audience(workflow).is_some_and(|audience| allowed.contains(&audience))
        })
        .collect();
    if candidates.len() <= 1 {
        return Ok(candidates.pop());
    }
    let ambiguous = |candidates: &[&CustomWorkflowDefinition]| -> anyhow::Error {
        let names = candidates
            .iter()
            .map(|workflow| workflow_name(workflow, target.as_str()))
            .collect::<Vec<_>>()
            .join("、");
        anyhow!("命令词「{name}」对应多个可用流程（{names}），请改用清单里的流程名调用")
    };
    if !args.is_empty() {
        // 带参数：只可能是 allow_args=true 的流程。
        candidates.retain(|workflow| workflow.allow_args);
        return match candidates.len() {
            0 => bail!("该自定义工作流不允许参数"),
            1 => Ok(Some(candidates[0])),
            _ => Err(ambiguous(&candidates)),
        };
    }
    // 空参数：优先 allow_args=false 的流程（裸命令按聊天触发走无参流程）；
    // 没有无参流程时，allow_args=true 的流程也允许不带参数调用。
    let no_args: Vec<&CustomWorkflowDefinition> = candidates
        .iter()
        .copied()
        .filter(|workflow| !workflow.allow_args)
        .collect();
    match no_args.len() {
        1 => Ok(Some(no_args[0])),
        n if n > 1 => Err(ambiguous(&no_args)),
        _ => Err(ambiguous(&candidates)),
    }
}

/// 解析模板引用：优先查命名模板表，查不到才当**裸文件名**回退。
///
/// # 为什么必须校验裸回退
///
/// `template` 是用户可写的字段，而且**会先过模板变量渲染**
/// （`context.render(step.template)`）。于是 `template: "{参数}"` 加上
/// `@流程../../secret.png` 就能把路径拼出来——变量值来自大厅聊天，
/// 任何人都能控制。渲染结果会一路进 `WorkflowOperation::ClickTemplate`
/// 去读文件，等于「任意路径读」+「UNC 外发」（`\\host\share\x.png` 会让
/// Windows 用当前凭据去访问网络共享）。
///
/// `docs/user-guide.md:248` 只承诺「可按需要配置模板匹配」，从没承诺裸路径；
/// 所以这里直接把裸回退收窄成**纯文件名**：
///
/// - 拒绝任何路径分隔符（`/`、`\`，含 Windows 的全角同形）；
/// - 拒绝 `..` 与盘符（`C:`）、UNC 前缀；
/// - 拒绝控制字符与前后空白。
///
/// 越界一律**报错**（不是静默忽略）：静默会让用户以为流程跑过了。
fn template_path(config: &CustomWorkflowConfig, template: &str) -> Result<PathBuf> {
    let template = template.trim();
    if template.is_empty() {
        bail!("custom workflow template is empty");
    }
    if let Some(configured) = config.templates.get(template) {
        return Ok(configured.clone());
    }
    // 命名模板已经查过，剩下的是「裸文件名」回退：这种情况才需要安全校验。
    if template.contains(['/', '\\', '\u{ff0f}', '\u{ff3c}']) {
        bail!("自定义流程模板名不能包含路径分隔符：{template}");
    }
    if template.contains("..") {
        bail!("自定义流程模板名不能包含「..」：{template}");
    }
    // 盘符（`C:`）与 UNC（`\\\\host\\share`）在上面两步已分别被「冒号前的单字母」
    // 与反斜杠挡住；这里再挡一次「裸冒号」，避免 `C:x.png` 这类相对盘符写法。
    if template.contains(':') {
        bail!("自定义流程模板名不能包含盘符或冒号：{template}");
    }
    if template.chars().any(char::is_control) {
        bail!("自定义流程模板名不能包含控制字符");
    }
    Ok(PathBuf::from(template))
}

/// 解析确认窗口里的「@确认 / @跳过」。
///
/// 不能按「首个 `:`/`]`」切正文：昵称本身可能带 `[战队]`、`A:B`，截出来的正文
/// 就不以命令词开头，确认永远失败。确认命令是**消息中的独立命令词**，因此直接
/// 扫描 `@`，要求它前面是消息开头或分隔符，取第一个能完整匹配的。
fn parse_confirmation(text: &str) -> Option<WorkflowConfirmationDecision> {
    let raw = text.trim();
    for (index, _) in raw.match_indices('@') {
        let preceded_by_separator = match raw[..index].chars().next_back() {
            None => true,
            Some(ch) => matches!(ch, ':' | '：' | ']' | '】' | ' ' | '\t'),
        };
        if !preceded_by_separator {
            continue;
        }
        if let Some(decision) = confirmation_decision_at(&raw[index..]) {
            return Some(decision);
        }
    }
    None
}

fn confirmation_decision_at(rest: &str) -> Option<WorkflowConfirmationDecision> {
    if let Some(tail) = rest.strip_prefix("@确认")
        && decision_boundary(tail.chars().next())
    {
        return Some(WorkflowConfirmationDecision::Confirm);
    }
    if let Some(tail) = rest.strip_prefix("@跳过")
        && decision_boundary(tail.chars().next())
    {
        return Some(WorkflowConfirmationDecision::Skip);
    }
    None
}

fn render_workflow_text(text: &str, context: &WorkflowContext) -> String {
    let mut output = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("{{") {
        output.push_str(&rest[..start]);
        let after_start = &rest[start + 2..];
        let Some(end) = after_start.find("}}") else {
            output.push_str(&rest[start..]);
            return output;
        };
        let key = after_start[..end].trim();
        if let Some(value) = workflow_variable(key, context) {
            output.push_str(&value);
        } else {
            output.push_str("{{");
            output.push_str(&after_start[..end]);
            output.push_str("}}");
        }
        rest = &after_start[end + 2..];
    }
    output.push_str(rest);
    output
}

fn required_region(step: &CustomWorkflowStep, error: &str) -> Result<WorkflowRect> {
    step.region
        .map(Into::into)
        .ok_or_else(|| anyhow!(error.to_string()))
}

fn resolved_poll_ms(step: &CustomWorkflowStep, default_poll_ms: u64) -> u64 {
    step.poll_ms.unwrap_or(default_poll_ms).max(MIN_POLL_MS)
}

fn custom_step_text(step: &CustomWorkflowStep, context: &WorkflowContext) -> String {
    let text = step.text.as_deref().unwrap_or("").trim();
    let value = if text.is_empty() {
        step.message.as_deref().unwrap_or("").trim()
    } else {
        text
    };
    context.render(value)
}

fn custom_step_message(step: &CustomWorkflowStep, context: &WorkflowContext) -> String {
    let message = step.message.as_deref().unwrap_or("").trim();
    let value = if message.is_empty() {
        step.text.as_deref().unwrap_or("").trim()
    } else {
        message
    };
    context.render(value)
}

fn custom_step_target(step: &CustomWorkflowStep, context: &WorkflowContext) -> String {
    let target = step.target.as_deref().unwrap_or("").trim();
    if target.is_empty() {
        // 缺省目标 = **可搜索候选名**，不是软件显示名。
        // 见 `WorkflowContext::searchable_name`：显示名永远不会出现在游戏好友列表里，
        // 拿它搜索必然落空（`identity-name-display-and-permission.md:116/130`）。
        context.searchable_name().to_string()
    } else {
        context.render(target)
    }
}

fn custom_hold_key_seconds(
    step: &CustomWorkflowStep,
    context: &WorkflowContext,
    max_seconds: u64,
) -> Result<u64> {
    if max_seconds == 0 {
        bail!("custom_workflows.max_hold_key_seconds 必须大于 0");
    }
    let argument = step.hold_seconds_arg.unwrap_or(1);
    if argument == 0 {
        bail!("hold_seconds_arg 必须从 1 开始");
    }
    let Some(raw) = context.argv.get(argument - 1) else {
        return Ok(1);
    };
    if !raw.bytes().all(|byte| byte.is_ascii_digit()) {
        bail!("按住按键时长必须是正整数秒，最大 {} 秒", max_seconds);
    }
    let seconds = raw
        .parse::<u64>()
        .map_err(|_| anyhow!("按住按键时长无效"))?;
    if seconds == 0 || seconds > max_seconds {
        bail!("按住按键时长必须在 1 到 {} 秒之间", max_seconds);
    }
    Ok(seconds)
}

fn step_consumes_wait(step: &CustomWorkflowStep, stable_absent_default: bool) -> bool {
    match step.step_type.trim() {
        "sleep" | "wait" | "hold_key" => true,
        "wait_template_absent" => step.stable_after_absent.unwrap_or(stable_absent_default),
        "wait_stable" | "wait_pixels_stable" => true,
        _ => false,
    }
}

fn parse_mouse_button(value: &str) -> Result<WorkflowMouseButton> {
    match value.trim().to_ascii_lowercase().as_str() {
        "left" => Ok(WorkflowMouseButton::Left),
        "middle" => Ok(WorkflowMouseButton::Middle),
        "right" => Ok(WorkflowMouseButton::Right),
        "" => bail!("custom workflow mouse_button step missing button"),
        value => bail!("unsupported custom workflow mouse button: {value}"),
    }
}

fn workflow_variable(key: &str, context: &WorkflowContext) -> Option<String> {
    match key {
        "workflow" | "workflow_name" => Some(context.workflow.clone()),
        "command" | "command_name" => Some(context.command.clone()),
        "args" | "param" | "params" => Some(context.args.clone()),
        "username" | "user" => Some(context.display_name().to_owned()),
        "message_type" => Some(context.message_type.clone()),
        "user_command" => Some(context.user_command.clone()),
        _ => key.strip_prefix("arg").and_then(|index| {
            let index = index.parse::<usize>().ok()?.checked_sub(1)?;
            context.argv.get(index).cloned()
        }),
    }
}

fn find_command_workflow<'a>(
    config: &'a CustomWorkflowConfig,
    command_text: &str,
    message_type: &str,
) -> Option<(&'a CustomWorkflowDefinition, &'a str, String)> {
    // 先收集再按「命令最长」选：`@测试流程` 不能被排在前面的短命令 `测试`
    // （`allow_args: true`）当成「测试 + 参数 流程」静默劫持。同长保持声明顺序。
    let mut best: Option<(&'a CustomWorkflowDefinition, &'a str, String, usize)> = None;
    for workflow in config.workflows.iter().filter(|workflow| workflow.enabled) {
        if !accepts_message_type(workflow, message_type) {
            continue;
        }
        for command in &workflow.commands {
            let command = command.trim().trim_start_matches('@');
            if command.is_empty() {
                continue;
            }
            let Some(rest) = strip_ascii_case_prefix(command_text, command) else {
                continue;
            };
            if !command_boundary(rest.chars().next()) && !workflow.allow_args {
                continue;
            }
            let args = command_args(rest);
            if !workflow.allow_args && !args.is_empty() {
                continue;
            }
            let length = command.chars().count();
            let longer = best
                .as_ref()
                .is_none_or(|(_, _, _, best_length)| length > *best_length);
            if longer {
                best = Some((workflow, command, args.to_string(), length));
            }
        }
    }
    best.map(|(workflow, command, args, _)| (workflow, command, args))
}

fn command_args(rest: &str) -> &str {
    rest.trim_start_matches(['：', ':', ' ', '\t', ']', '】'])
        .trim_end_matches([']', '】'])
        .trim()
}

fn workflow_name(workflow: &CustomWorkflowDefinition, fallback: &str) -> String {
    let name = workflow.name.trim();
    if name.is_empty() {
        fallback.to_string()
    } else {
        name.to_string()
    }
}

fn workflow_matches_name(workflow: &CustomWorkflowDefinition, target: &str) -> bool {
    normalize_name(&workflow.name) == target
        || workflow
            .commands
            .iter()
            .any(|command| normalize_name(command.trim().trim_start_matches('@')) == target)
}

fn accepts_message_type(workflow: &CustomWorkflowDefinition, message_type: &str) -> bool {
    workflow.message_types.is_empty()
        || workflow
            .message_types
            .iter()
            .any(|item| item.eq_ignore_ascii_case(message_type))
}

/// 流程对 AI 聊天的开放范围：空或含 `blue` → 所有人；只含 `pink` → 仅好友；
/// 只含无法识别的来源 → 不向 AI 开放。
fn workflow_audience(workflow: &CustomWorkflowDefinition) -> Option<WorkflowAudience> {
    if workflow.message_types.is_empty()
        || workflow
            .message_types
            .iter()
            .any(|item| item.eq_ignore_ascii_case("blue"))
    {
        return Some(WorkflowAudience::Everyone);
    }
    if workflow
        .message_types
        .iter()
        .any(|item| item.eq_ignore_ascii_case("pink"))
    {
        return Some(WorkflowAudience::FriendOnly);
    }
    None
}

fn strip_ascii_case_prefix<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    if text.len() < prefix.len() || !text.is_char_boundary(prefix.len()) {
        return None;
    }
    let candidate = &text[..prefix.len()];
    candidate
        .eq_ignore_ascii_case(prefix)
        .then(|| &text[prefix.len()..])
}

fn decision_boundary(ch: Option<char>) -> bool {
    match ch {
        None => true,
        Some(ch) => {
            ch.is_whitespace()
                || matches!(
                    ch,
                    '，' | ',' | '。' | '.' | '!' | '！' | '?' | '？' | ']' | '】'
                )
        }
    }
}

fn command_boundary(ch: Option<char>) -> bool {
    decision_boundary(ch)
}

fn normalize_name(text: &str) -> String {
    // 流程名与命令词都允许带前导 `@`：统一去掉后再比较，
    // 这样 `@点歌` 与 `点歌` 都能命中同一个流程（AI 传参常见带 `@`）。
    // 同时折叠内部空白/控制字符：清单渲染走 `collapse_single_line`，两边必须同口径，
    // 否则名字里带连续空格/换行的流程会在清单里显示成折叠后的样子、模型照抄却匹配不上。
    collapse_single_line(text.trim().trim_start_matches('@'))
        .trim()
        .to_ascii_lowercase()
}

fn joined_command(command: &str, args: &str) -> String {
    if args.is_empty() {
        command.to_string()
    } else {
        format!("{command} {args}")
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::config::bundled_config;
    use crate::features::command::CommandObservation;

    fn envelope(username: &str, message_type: &str, command: &str) -> CommandEnvelope {
        CommandEnvelope::new(
            command,
            username,
            message_type,
            command,
            CommandObservation::default(),
        )
        .expect("command envelope")
    }

    struct RecordingPort {
        events: Vec<String>,
        confirmation: FreshMessageOutcome,
    }

    impl RecordingPort {
        fn new(confirmation: FreshMessageOutcome) -> Self {
            Self {
                events: Vec::new(),
                confirmation,
            }
        }
    }

    impl CustomWorkflowExecutionPort for RecordingPort {
        fn send_hall(&mut self, message: &str) -> Result<()> {
            self.events.push(format!("send:{message}"));
            Ok(())
        }

        fn wait_for_fresh_message(
            &mut self,
            confirmation: &WorkflowConfirmation,
            accepts_text: fn(&str) -> bool,
        ) -> Result<FreshMessageOutcome> {
            self.events.push(format!(
                "wait:{}:{}",
                confirmation.timeout_ms, confirmation.poll_ms
            ));
            if let FreshMessageOutcome::Message(message) = &self.confirmation {
                assert!(accepts_text(message));
            }
            Ok(self.confirmation.clone())
        }

        fn execute_action_plan(
            &mut self,
            workflow: &str,
            operations: Vec<WorkflowOperation>,
        ) -> Result<()> {
            self.events.push(format!(
                "action-plan:{workflow}:{}",
                operations
                    .iter()
                    .map(operation_label)
                    .collect::<Vec<_>>()
                    .join(",")
            ));
            Ok(())
        }

        fn execute_capability(
            &mut self,
            workflow: &str,
            capability: WorkflowCapability,
        ) -> Result<()> {
            self.events.push(format!(
                "capability:{workflow}:{}",
                capability_label(&capability)
            ));
            Ok(())
        }
    }

    fn defaults() -> WorkflowDefaults {
        WorkflowDefaults {
            default_timeout_ms: 4_000,
            default_poll_ms: 20,
            default_step_wait_ms: 300,
            decision_timeout_ms: 20_000,
            decision_poll_ms: 2_000,
            after_activate_ms: 80,
            clipboard_hold_ms: 120,
            stability_mean_threshold: 1.5,
            stability_changed_ratio_threshold: 0.02,
        }
    }

    fn workflow() -> CustomWorkflowDefinition {
        CustomWorkflowDefinition {
            enabled: true,
            name: "example".to_string(),
            description: String::new(),
            commands: vec!["测试流程".to_string()],
            allow_args: true,
            message_types: vec!["blue".to_string()],
            confirm_before_run: false,
            confirm_message: String::new(),
            confirm_message_types: vec!["blue".to_string()],
            confirm_timeout_ms: None,
            confirm_poll_ms: None,
            steps: vec![step("key")],
            success_message: String::new(),
        }
    }

    fn config(workflow: CustomWorkflowDefinition) -> CustomWorkflowConfig {
        CustomWorkflowConfig {
            enabled: true,
            default_threshold: 0.9,
            wait_template_absent_stable_default: true,
            max_hold_key_seconds: 10,
            templates: HashMap::from([("button".to_string(), PathBuf::from("assets/button.png"))]),
            workflows: vec![workflow],
        }
    }

    #[test]
    fn configuration_rejects_unsupported_steps_before_runtime_startup() {
        let mut value = workflow();
        value.steps = vec![step("unsupported")];

        let error = config(value).validate().unwrap_err();

        assert!(
            error
                .to_string()
                .contains("unsupported custom workflow step type: unsupported")
        );
    }

    #[test]
    fn configuration_rejects_missing_step_fields_before_runtime_startup() {
        for (kind, expected) in [
            ("key", "step key is empty"),
            ("click", "missing point"),
            ("mouse_button", "missing button"),
            ("wait_template", "template is empty"),
            ("wait_text", "missing text"),
            ("paste", "missing text"),
            ("send_chat", "missing message"),
            ("send_current_chat", "missing message"),
            ("send_friend_message", "missing message"),
        ] {
            let mut value = workflow();
            let mut invalid = step(kind);
            invalid.key = None;
            value.steps = vec![invalid];

            let error = config(value).validate().unwrap_err();

            assert!(
                error.to_string().contains(expected),
                "kind={kind} error={error:#}"
            );
        }
    }

    fn step(kind: &str) -> CustomWorkflowStep {
        CustomWorkflowStep {
            step_type: kind.to_string(),
            template: None,
            region: None,
            point: None,
            click_offset: None,
            key: Some("F".to_string()),
            button: None,
            target: None,
            text: None,
            message: None,
            threshold: None,
            timeout_ms: None,
            poll_ms: None,
            wait_ms: None,
            hold_seconds_arg: None,
            stable_after_absent: None,
            order_by: None,
            index: None,
        }
    }

    fn invocation(args: &str) -> CustomWorkflowInvocation {
        CustomWorkflowInvocation {
            command: CustomWorkflowCommand {
                name: "测试流程".to_string(),
                workflow: "example".to_string(),
                args: args.to_string(),
            },
            username: "用户".to_string(),
            actor_display: String::new(),
            message_type: "blue".to_string(),
            user_command: joined_command("@测试流程", args),
            ai: None,
        }
    }

    fn prepared_step(kind: &str) -> PreparedWorkflowStep {
        let mut value = step(kind);
        match kind {
            "sleep" | "wait" => value.wait_ms = Some(10),
            "click" => value.point = Some(PointConfig::new(1, 2)),
            "mouse_button" => value.button = Some("middle".to_string()),
            "click_template" | "wait_template" | "wait_template_absent" => {
                value.template = Some("button".to_string());
                value.region = Some(RectConfig {
                    x: 1,
                    y: 2,
                    width: 3,
                    height: 4,
                });
            }
            "wait_stable" | "wait_pixels_stable" => {
                value.region = Some(RectConfig {
                    x: 1,
                    y: 2,
                    width: 3,
                    height: 4,
                });
            }
            "click_text" | "wait_text" | "paste" | "paste_text" => {
                value.text = Some("文本".to_string());
                if matches!(kind, "click_text" | "wait_text") {
                    value.region = Some(RectConfig {
                        x: 1,
                        y: 2,
                        width: 3,
                        height: 4,
                    });
                }
            }
            "send_chat" | "reply" | "send_current_chat" => {
                value.message = Some("消息".to_string());
            }
            "send_friend_message" | "friend_reply" => {
                value.message = Some("消息".to_string());
                value.target = Some("好友".to_string());
            }
            "invite_user" | "invite_current_user" => {
                value.target = Some("好友".to_string());
            }
            _ => {}
        }
        let service = CustomWorkflowService::new(config(workflow()), defaults());
        let service_config = service.config();
        service
            .prepare_step(
                &service_config,
                &value,
                &WorkflowContext::new(&invocation("3")),
            )
            .unwrap()
    }

    fn only_action_plan(plan: &WorkflowPlan) -> &[WorkflowOperation] {
        match plan.steps.as_slice() {
            [WorkflowPlanStep::ActionPlan(operations)] => operations,
            steps => panic!("expected one action plan, got {steps:?}"),
        }
    }

    #[test]
    fn execute_owns_confirmation_operations_and_success_message() {
        let mut value = workflow();
        value.confirm_before_run = true;
        value.confirm_message = "确认 {{username}}".to_string();
        value.success_message = "完成 {{arg1}}".to_string();
        let service = CustomWorkflowService::new(config(value), defaults());
        let mut port = RecordingPort::new(FreshMessageOutcome::Message("用户：@确认".to_string()));

        let completion = service.execute(&invocation("3"), &mut port).unwrap();

        assert_eq!(completion, WorkflowCompletion::Completed);
        assert_eq!(
            port.events,
            [
                "send:确认 用户",
                "wait:20000:2000",
                "action-plan:example:press_key,wait",
                "send:完成 3",
            ]
        );
    }

    #[test]
    fn confirmation_and_username_variable_use_the_display_name() {
        // 外部源私聊的命令主语是 UID；确认文案与 {username} 变量都不能念它。
        let mut value = workflow();
        value.confirm_before_run = true;
        value.success_message = "完成 {{username}}".to_owned();
        let service = CustomWorkflowService::new(config(value), defaults());
        let mut port = RecordingPort::new(FreshMessageOutcome::Message("用户：@确认".to_owned()));
        let mut invocation = invocation("3");
        invocation.username = "900000001".to_owned();
        invocation.actor_display = "显示名甲".to_owned();

        let completion = service.execute(&invocation, &mut port).unwrap();

        assert_eq!(completion, WorkflowCompletion::Completed);
        let sent = port.events.join(
            "
",
        );
        assert!(
            sent.contains("显示名甲 请求执行"),
            "确认文案应用显示名: {sent}"
        );
        assert!(!sent.contains("900000001"), "文案不应出现 UID: {sent}");
        assert!(
            sent.contains("完成 显示名甲"),
            "用户名变量应用显示名: {sent}"
        );
    }

    #[test]
    fn execute_timeout_cancels_without_running_any_operation() {
        let mut value = workflow();
        value.confirm_before_run = true;
        let service = CustomWorkflowService::new(config(value), defaults());
        let mut port = RecordingPort::new(FreshMessageOutcome::Timeout);

        let completion = service.execute(&invocation(""), &mut port).unwrap();

        assert_eq!(completion, WorkflowCompletion::Cancelled);
        assert_eq!(
            port.events,
            [
                "send:用户 请求执行 测试流程,@确认@跳过",
                "wait:20000:2000",
                "send:自定义流程确认超时,已取消",
            ]
        );
    }

    #[test]
    fn execute_skip_and_stop_cancel_silently() {
        let mut value = workflow();
        value.confirm_before_run = true;
        let service = CustomWorkflowService::new(config(value), defaults());

        for outcome in [
            FreshMessageOutcome::Message("用户：@跳过".to_string()),
            FreshMessageOutcome::Stopped,
        ] {
            let mut port = RecordingPort::new(outcome);
            assert_eq!(
                service.execute(&invocation(""), &mut port).unwrap(),
                WorkflowCompletion::Cancelled
            );
            assert_eq!(port.events.len(), 2);
            assert!(port.events[0].starts_with("send:"));
            assert!(port.events[1].starts_with("wait:"));
        }
    }

    #[test]
    fn execute_validates_the_complete_plan_before_any_port_call() {
        let mut value = workflow();
        value.confirm_before_run = true;
        value.steps.push(step("unsupported"));
        let service = CustomWorkflowService::new(config(value), defaults());
        let mut port = RecordingPort::new(FreshMessageOutcome::Timeout);

        assert!(service.execute(&invocation(""), &mut port).is_err());
        assert!(port.events.is_empty());
    }

    #[test]
    fn execute_groups_mechanical_steps_and_splits_them_at_typed_capabilities() {
        let mut value = workflow();
        let mut click = step("click");
        click.point = Some(PointConfig::new(1, 2));
        let mut friend = step("send_friend_message");
        friend.target = Some("好友".to_string());
        friend.message = Some("消息".to_string());
        let mut paste = step("paste");
        paste.text = Some("文本".to_string());
        let mut invite = step("invite_user");
        invite.target = Some("好友".to_string());
        value.steps = vec![step("key"), click, friend, paste, invite];
        let service = CustomWorkflowService::new(config(value), defaults());
        let mut port = RecordingPort::new(FreshMessageOutcome::Stopped);

        assert_eq!(
            service.execute(&invocation(""), &mut port).unwrap(),
            WorkflowCompletion::Completed
        );
        assert_eq!(
            port.events,
            [
                "action-plan:example:press_key,wait,click,wait",
                "capability:example:send_friend_message",
                "action-plan:example:wait,paste_text,wait",
                "capability:example:invite_user",
                "action-plan:example:wait",
            ]
        );
    }

    #[test]
    fn parses_chat_commands_with_all_supported_argument_layouts() {
        let service = CustomWorkflowService::new(config(workflow()), defaults());
        for (command, expected) in [
            ("@测试流程 123 abc", "123 abc"),
            ("@测试流程123 abc", "123 abc"),
            ("@测试流程：123 abc", "123 abc"),
        ] {
            let parsed = service
                .parse_chat(&envelope("用户", "blue", command))
                .unwrap();
            assert_eq!(parsed.command.args, expected);
            assert_eq!(parsed.raw, "测试流程 123 abc");
        }
    }

    #[test]
    fn chat_parser_respects_enablement_source_and_no_argument_boundary() {
        let mut value = workflow();
        value.allow_args = false;
        let service = CustomWorkflowService::new(config(value.clone()), defaults());
        assert!(
            service
                .parse_chat(&envelope("用户", "blue", "@测试流程"))
                .is_some()
        );
        assert!(
            service
                .parse_chat(&envelope("用户", "blue", "@测试流程参数"))
                .is_none()
        );
        assert!(
            service
                .parse_chat(&envelope("用户", "pink", "@测试流程"))
                .is_none()
        );

        value.message_types.clear();
        let mut disabled = config(value);
        disabled.enabled = false;
        let service = CustomWorkflowService::new(disabled, defaults());
        assert!(
            service
                .parse_chat(&envelope("用户", "blue", "@测试流程"))
                .is_none()
        );
    }

    #[test]
    fn remote_prepare_uses_first_command_and_bypasses_chat_source_filter() {
        let mut value = workflow();
        value.commands = vec!["@入口".to_string(), "别名".to_string()];
        value.message_types = vec!["pink".to_string()];
        let service = CustomWorkflowService::new(config(value), defaults());

        let prepared = service.prepare_remote("example", "5").unwrap();

        assert_eq!(prepared.raw, "入口 5");
        assert_eq!(prepared.matched, "入口");
        assert_eq!(prepared.command.workflow, "example");
    }

    #[test]
    fn workflow_without_commands_is_remote_only() {
        let mut value = workflow();
        value.name = "鼠标中键".to_string();
        value.commands.clear();
        value.allow_args = false;
        value.message_types = vec!["pink".to_string()];
        let service = CustomWorkflowService::new(config(value), defaults());
        let chat = envelope("用户", "pink", "@鼠标中键");

        assert!(!service.claims_chat(&chat));
        assert!(service.parse_chat(&chat).is_none());

        let prepared = service.prepare_remote("鼠标中键", "").unwrap();
        assert_eq!(prepared.raw, "鼠标中键");
        assert_eq!(prepared.matched, "鼠标中键");
        assert_eq!(prepared.command.workflow, "鼠标中键");
    }

    #[test]
    fn shared_config_is_read_again_for_each_command() {
        let mut initial = config(workflow());
        initial.enabled = false;
        let shared = Arc::new(RwLock::new(initial));
        let service = CustomWorkflowService::with_live_config(shared.clone(), defaults());
        let chat = envelope("用户", "blue", "@测试流程");
        assert!(!service.claims_chat(&chat));

        *shared.write().unwrap() = config(workflow());

        assert!(service.claims_chat(&chat));
        assert!(service.parse_chat(&chat).is_some());
    }

    #[test]
    fn default_control_commands_resolve_shared_prefixes_and_duration_arguments() {
        // 配置来自编译进二进制的 `src/config/test.full.yaml`；`tests/` 不入库。
        let app = bundled_config();
        let service = CustomWorkflowService::new(app.custom_workflows, defaults());

        for (text, workflow, args) in [
            ("@C", "press-control", ""),
            ("@CW 3", "control-hold-w", "3"),
            ("@CS 2", "control-hold-s", "2"),
            ("@CA", "control-hold-a", ""),
            ("@CD 10", "control-hold-d", "10"),
        ] {
            let chat = envelope("用户", "pink", text);
            assert!(
                service.claims_chat(&chat),
                "command was not claimed: {text}"
            );
            let parsed = service
                .parse_chat(&chat)
                .unwrap_or_else(|| panic!("command was not parsed: {text}"));
            assert_eq!(parsed.command.workflow, workflow);
            assert_eq!(parsed.command.args, args);
        }

        let middle = envelope("用户", "pink", "@鼠标中键");
        assert!(!service.claims_chat(&middle));
        assert!(service.parse_chat(&middle).is_none());
        assert!(service.prepare_remote("鼠标中键", "").is_ok());
    }

    #[test]
    fn list_keeps_enabled_definitions_even_when_global_switch_is_off() {
        let mut first = workflow();
        first.name.clear();
        let mut second = workflow();
        second.name = "disabled".to_string();
        second.enabled = false;
        let mut config = config(first);
        config.enabled = false;
        config.workflows.push(second);
        let service = CustomWorkflowService::new(config, defaults());

        assert_eq!(
            service.list(),
            vec![CustomWorkflowSummary {
                name: "测试流程".to_string(),
                commands: vec!["测试流程".to_string()],
                allow_args: true,
                confirm_before_run: false,
            }]
        );
    }

    #[test]
    fn lock_key_normalizes_workflow_and_arguments() {
        let first = CustomWorkflowCommand {
            name: "ignored".to_string(),
            workflow: " Test-Flow ".to_string(),
            args: "A：B".to_string(),
        };
        let second = CustomWorkflowCommand {
            name: "different".to_string(),
            workflow: "test flow".to_string(),
            args: "a b".to_string(),
        };

        assert_eq!(first.lock_key(), second.lock_key());
        assert_eq!(first.lock_key(), "custom_workflow:testflow:ab");
    }

    #[test]
    fn context_renders_all_variables_and_preserves_unknown_values() {
        let context = WorkflowContext::new(&invocation("123 abc"));
        assert_eq!(
            context.render(
                "{{workflow}}|{{command}}|{{args}}|{{arg1}}|{{arg2}}|{{username}}|{{message_type}}|{{user_command}}|{{unknown}}"
            ),
            "example|测试流程|123 abc|123|abc|用户|blue|@测试流程 123 abc|{{unknown}}"
        );
    }

    #[test]
    fn prepare_builds_confirmation_and_success_message_before_execution() {
        let mut value = workflow();
        value.confirm_before_run = true;
        value.confirm_message = "{{username}} 确认 {{arg1}}".to_string();
        value.confirm_message_types = vec!["PINK".to_string()];
        value.confirm_poll_ms = Some(1);
        value.success_message = "完成 {{args}}".to_string();
        let service = CustomWorkflowService::new(config(value), defaults());

        let plan = service.prepare(&invocation("3")).unwrap();

        assert_eq!(plan.success_message.as_deref(), Some("完成 3"));
        let confirmation = plan.confirmation.unwrap();
        assert_eq!(confirmation.message, "用户 确认 3");
        assert_eq!(confirmation.poll_ms, MIN_POLL_MS);
        assert!(confirmation.requires_multiple_conversations());
    }

    #[test]
    fn prepare_rejects_any_later_invalid_step_before_returning_a_plan() {
        let mut value = workflow();
        value.steps = vec![step("key"), step("unsupported")];
        let service = CustomWorkflowService::new(config(value), defaults());

        let error = service.prepare(&invocation("")).unwrap_err();

        assert!(
            error
                .to_string()
                .contains("unsupported custom workflow step type: unsupported")
        );
    }

    #[test]
    fn prepare_rejects_missing_fields_for_each_effectful_step() {
        for (kind, expected) in [
            ("key", "step key is empty"),
            ("click", "missing point"),
            ("mouse_button", "missing button"),
            ("wait_template", "template is empty"),
            ("wait_text", "missing text"),
            ("paste", "missing text"),
            ("send_chat", "missing message"),
            ("send_current_chat", "missing message"),
            ("send_friend_message", "missing message"),
        ] {
            let mut value = workflow();
            let mut invalid = step(kind);
            invalid.key = None;
            value.steps = vec![invalid];
            let error = CustomWorkflowService::new(config(value), defaults())
                .prepare(&invocation(""))
                .unwrap_err();
            assert!(
                error.to_string().contains(expected),
                "kind={kind} error={error:#}"
            );
        }
    }

    #[test]
    fn prepare_supports_every_current_step_alias() {
        for (left, right) in [
            ("sleep", "wait"),
            ("key", "press_key"),
            ("wait_stable", "wait_pixels_stable"),
            ("paste", "paste_text"),
            ("send_chat", "reply"),
            ("send_friend_message", "friend_reply"),
            ("invite_user", "invite_current_user"),
        ] {
            assert_eq!(prepared_step(left), prepared_step(right));
        }

        assert_eq!(
            prepared_step("return_primary"),
            PreparedWorkflowStep::Mechanical(WorkflowOperation::ReturnListenerResidency)
        );
        assert_eq!(
            prepared_step("ensure_primary"),
            PreparedWorkflowStep::Mechanical(WorkflowOperation::EnsureResidency {
                target: WorkflowResidency::Primary,
            })
        );

        for kind in [
            "hold_key",
            "activate_game",
            "focus_game",
            "click",
            "mouse_button",
            "click_template",
            "wait_template",
            "wait_template_absent",
            "click_text",
            "wait_text",
            "send_current_chat",
            "ensure_current_hall",
        ] {
            let _ = prepared_step(kind);
        }
    }

    #[test]
    fn mouse_button_accepts_only_named_primary_buttons() {
        for (configured, expected) in [
            ("left", WorkflowMouseButton::Left),
            ("MIDDLE", WorkflowMouseButton::Middle),
            ("right", WorkflowMouseButton::Right),
        ] {
            let mut value = step("mouse_button");
            value.button = Some(configured.to_string());
            let service = CustomWorkflowService::new(config(workflow()), defaults());
            let service_config = service.config();
            assert_eq!(
                service
                    .prepare_step(
                        &service_config,
                        &value,
                        &WorkflowContext::new(&invocation("")),
                    )
                    .unwrap(),
                PreparedWorkflowStep::Mechanical(WorkflowOperation::ClickMouseButton {
                    button: expected,
                })
            );
        }

        let mut value = workflow();
        let mut invalid = step("mouse_button");
        invalid.button = Some("back".to_string());
        value.steps = vec![invalid];
        let error = config(value).validate().unwrap_err();
        assert!(
            error
                .to_string()
                .contains("unsupported custom workflow mouse button: back")
        );
    }

    #[test]
    fn prepare_resolves_template_defaults_and_explicit_post_wait() {
        let mut value = workflow();
        let mut template = step("click_template");
        template.template = Some("button".to_string());
        template.region = Some(RectConfig {
            x: 10,
            y: 20,
            width: 30,
            height: 40,
        });
        template.wait_ms = Some(75);
        value.steps = vec![template];
        let plan = CustomWorkflowService::new(config(value), defaults())
            .prepare(&invocation(""))
            .unwrap();

        let operations = only_action_plan(&plan);
        assert_eq!(operations.len(), 2);
        assert!(matches!(
            &operations[0],
            WorkflowOperation::ClickTemplate {
                template,
                threshold,
                timeout_ms: 4_000,
                poll_ms: 50,
                ..
            } if template == &PathBuf::from("assets/button.png") && *threshold == 0.9
        ));
        assert_eq!(operations[1], WorkflowOperation::Wait { duration_ms: 75 });
    }

    #[test]
    fn click_selector_maps_order_by_and_index() {
        let mut value = workflow();
        let mut template = step("click_template");
        template.template = Some("button".to_string());
        template.region = Some(RectConfig {
            x: 10,
            y: 20,
            width: 30,
            height: 40,
        });
        template.order_by = Some("Vertical".to_string());
        template.index = Some(-1);
        value.steps = vec![template];
        let plan = CustomWorkflowService::new(config(value), defaults())
            .prepare(&invocation(""))
            .unwrap();

        assert!(matches!(
            &only_action_plan(&plan)[0],
            WorkflowOperation::ClickTemplate {
                selector: Some(selector),
                ..
            } if selector.order_by == WorkflowOrderBy::Vertical && selector.index == -1
        ));
    }

    #[test]
    fn selector_defaults_to_score_when_only_index_is_configured() {
        let mut value = workflow();
        let mut text = step("click_text");
        text.text = Some("目标".to_string());
        text.region = Some(RectConfig {
            x: 1,
            y: 2,
            width: 3,
            height: 4,
        });
        text.index = Some(1);
        value.steps = vec![text];
        let plan = CustomWorkflowService::new(config(value), defaults())
            .prepare(&invocation(""))
            .unwrap();

        assert!(matches!(
            &only_action_plan(&plan)[0],
            WorkflowOperation::ClickText {
                selector: Some(selector),
                ..
            } if selector.order_by == WorkflowOrderBy::Score && selector.index == 1
        ));
    }

    #[test]
    fn selector_is_rejected_on_steps_that_only_wait_or_send() {
        for kind in ["wait_template", "wait_text", "send_chat"] {
            let mut value = workflow();
            let mut invalid = step(kind);
            match kind {
                "wait_template" => {
                    invalid.template = Some("button".to_string());
                    invalid.region = Some(RectConfig {
                        x: 1,
                        y: 2,
                        width: 3,
                        height: 4,
                    });
                }
                "wait_text" => {
                    invalid.text = Some("目标".to_string());
                    invalid.region = Some(RectConfig {
                        x: 1,
                        y: 2,
                        width: 3,
                        height: 4,
                    });
                }
                _ => invalid.message = Some("文案".to_string()),
            }
            invalid.index = Some(0);
            value.steps = vec![invalid];

            let error = config(value).validate().unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("只有 click_template 和 click_text"),
                "kind={kind} error={error:#}"
            );
        }
    }

    #[test]
    fn unknown_order_by_is_rejected_with_allowed_values() {
        let mut value = workflow();
        let mut invalid = step("click_template");
        invalid.template = Some("button".to_string());
        invalid.region = Some(RectConfig {
            x: 1,
            y: 2,
            width: 3,
            height: 4,
        });
        invalid.order_by = Some("random".to_string());
        value.steps = vec![invalid];

        let error = config(value).validate().unwrap_err();
        assert!(
            error.to_string().contains("score/horizontal/vertical/area"),
            "error={error:#}"
        );
    }

    #[test]
    fn absent_template_stability_consumes_wait_but_disabled_stability_adds_it() {
        let make_plan = |stable_after_absent| {
            let mut value = workflow();
            let mut absent = step("wait_template_absent");
            absent.template = Some("button".to_string());
            absent.region = Some(RectConfig {
                x: 1,
                y: 2,
                width: 3,
                height: 4,
            });
            absent.wait_ms = Some(80);
            absent.stable_after_absent = Some(stable_after_absent);
            value.steps = vec![absent];
            CustomWorkflowService::new(config(value), defaults())
                .prepare(&invocation(""))
                .unwrap()
        };

        let stable = make_plan(true);
        let stable_operations = only_action_plan(&stable);
        assert_eq!(stable_operations.len(), 1);
        assert!(matches!(
            &stable_operations[0],
            WorkflowOperation::WaitTemplateAbsent {
                stability: Some(WorkflowPixelStability { timeout_ms: 80, .. }),
                ..
            }
        ));

        let not_stable = make_plan(false);
        let not_stable_operations = only_action_plan(&not_stable);
        assert_eq!(not_stable_operations.len(), 2);
        assert!(matches!(
            &not_stable_operations[0],
            WorkflowOperation::WaitTemplateAbsent {
                stability: None,
                ..
            }
        ));
        assert_eq!(
            not_stable_operations[1],
            WorkflowOperation::Wait { duration_ms: 80 }
        );
    }

    #[test]
    fn hold_key_uses_selected_argument_and_never_adds_post_wait() {
        let mut value = workflow();
        let mut hold = step("hold_key");
        hold.key = Some("{{command}}".to_string());
        hold.hold_seconds_arg = Some(2);
        hold.wait_ms = Some(999);
        value.steps = vec![hold];
        let plan = CustomWorkflowService::new(config(value), defaults())
            .prepare(&invocation("unused 7"))
            .unwrap();

        assert_eq!(
            only_action_plan(&plan),
            [WorkflowOperation::HoldKey {
                key: "测试流程".to_string(),
                duration_seconds: 7,
            }]
        );
    }

    #[test]
    fn friend_and_invite_targets_default_to_triggering_user() {
        let mut value = workflow();
        let mut friend = step("send_friend_message");
        friend.message = Some("你好 {{username}}".to_string());
        let invite = step("invite_user");
        value.steps = vec![friend, invite];
        let plan = CustomWorkflowService::new(config(value), defaults())
            .prepare(&invocation(""))
            .unwrap();

        assert!(plan.steps.iter().any(|step| matches!(
            step,
            WorkflowPlanStep::Capability(WorkflowCapability::SendFriendMessage {
                target,
                message,
            }) if target == "用户" && message == "你好 用户"
        )));
        assert!(plan.steps.iter().any(|step| matches!(
            step,
            WorkflowPlanStep::Capability(WorkflowCapability::InviteUser { target })
                if target == "用户"
        )));
    }

    /// B06-P1-07：`send_friend_message` / `invite_user` 的缺省目标必须是
    /// **可搜索候选名**（备注串 → 真实昵称），绝不能是软件显示名。
    ///
    /// `identity-name-display-and-permission.md:116` 写死「软件显示名不会出现在游戏里，
    /// 因此永远不参与搜索」、`:130`「绝不当搜索候选」。旧实现无条件返回
    /// `context.display_name()`，而组合层填的 `actor_display` 正是
    /// `identity.player_name()`（显示名优先）——于是在面板里填了显示名的玩家，
    /// 缺省好友消息/邀请全部搜不到人（屏幕上根本没有这个名字）。
    #[test]
    fn default_workflow_targets_use_a_searchable_name_not_the_display_name() {
        let mut value = workflow();
        let mut friend = step("send_friend_message");
        friend.message = Some("你好".to_string());
        let invite = step("invite_user");
        value.steps = vec![friend, invite];
        let service = CustomWorkflowService::new(config(value), defaults());

        let targets = |invocation: &CustomWorkflowInvocation| {
            let plan = service.prepare(invocation).unwrap();
            plan.steps
                .iter()
                .filter_map(|step| match step {
                    WorkflowPlanStep::Capability(WorkflowCapability::InviteUser { target }) => {
                        Some(target.clone())
                    }
                    WorkflowPlanStep::Capability(WorkflowCapability::SendFriendMessage {
                        target,
                        ..
                    }) => Some(target.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };

        // OCR 路径：主语就是**备注串**（屏幕上显示的名字），显示名只是软件内标签。
        let mut ocr = invocation("");
        ocr.username = "备注串甲".to_owned();
        ocr.actor_display = "软件显示名乙".to_owned();
        assert_eq!(
            targets(&ocr),
            vec!["备注串甲".to_string(), "备注串甲".to_string()],
            "缺省目标必须用备注串，不能用软件显示名"
        );

        // 外部聊天源路径：主语是纯数字 UID，不能拿去搜索；
        // 显示名为空时组合层填的就是真实昵称，应作为候选。
        let mut external = invocation("");
        external.username = "900000001".to_owned();
        external.actor_display = "真名丙".to_owned();
        assert_eq!(
            targets(&external),
            vec!["真名丙".to_string(), "真名丙".to_string()],
            "主语是内部键时必须退回真实昵称，且绝不把 UID 当搜索名"
        );

        // 两者都是内部键时宁可报错，也不能把 UID/UUID 交给好友搜索。
        let mut hopeless = invocation("");
        hopeless.username = "900000001".to_owned();
        hopeless.actor_display = "00000000-0000-4000-8000-000000000001".to_owned();
        assert!(
            service.prepare(&hopeless).is_err(),
            "解析不出可搜索名时必须在进 UI 前失败"
        );
    }

    /// B06-P1-05：模板变量可以拼进 `template` 路径，必须挡在文件访问之前。
    ///
    /// `template` 会先过 `context.render(...)`，而变量来自大厅聊天：`{参数}` 加
    /// `@流程../../x.png` 就能构造任意路径；`\\host\share` 还是 UNC（Windows 会带当前
    /// 凭据去访问）。`docs/user-guide.md:248` 只承诺「命名模板」，没承诺裸路径。
    #[test]
    fn rendered_template_names_cannot_escape_into_paths() {
        let service = CustomWorkflowService::new(config(workflow()), defaults());
        let prepare_with = |template: &str| {
            let mut value = workflow();
            let mut click = step("click_template");
            click.template = Some(template.to_string());
            // 模板步骤一律要求 region；本测试只关心路径校验，给一个合法区域。
            click.region = Some(RectConfig {
                x: 1,
                y: 2,
                width: 3,
                height: 4,
            });
            value.steps = vec![click];
            CustomWorkflowService::new(config(value), defaults()).prepare(&invocation(""))
        };
        let _ = &service;

        for hostile in [
            "../../secret.png",
            "..\\..\\secret.png",
            "/etc/passwd.png",
            "C:\\Windows\\win.ini",
            "C:x.png",
            "\\\\host\\share\\x.png",
            "sub/button.png",
            "sub\\button.png",
            "全角／分隔.png",
        ] {
            let error = prepare_with(hostile)
                .err()
                .unwrap_or_else(|| panic!("{hostile} 必须被拒绝"));
            assert!(
                error.to_string().contains("模板名"),
                "{hostile} 的报错应说明是模板名不合法，实际：{error}"
            );
        }

        // 命名模板照旧可用。
        assert!(prepare_with("button").is_ok(), "命名模板不能被误伤");
        // 裸文件名（无分隔符、无父目录）仍然允许：那是既有的回退行为。
        assert!(prepare_with("plain_name.png").is_ok());
    }

    #[test]
    fn confirmation_parser_requires_a_complete_command_boundary() {
        assert_eq!(
            parse_confirmation("用户：@确认"),
            Some(WorkflowConfirmationDecision::Confirm)
        );
        assert_eq!(
            parse_confirmation("[用户]：@跳过！"),
            Some(WorkflowConfirmationDecision::Skip)
        );
        assert_eq!(parse_confirmation("用户：@确认其他"), None);
    }

    /// 回归：昵称/消息头自带 `:`、`]`、`】` 时，按「首个分隔符」切正文会把
    /// `@确认` 截成 `玩家：@确认` 之类的残片，确认永远失败。
    #[test]
    fn confirmation_parser_survives_nicknames_with_delimiters() {
        for text in [
            "[战队]玩家：@确认",
            "A:B：@确认",
            "[公会】甲]：@跳过",
            "玩家]：@确认",
            "玩家：@确认]",
            "玩家：@跳过！",
        ] {
            let expected = if text.contains("@跳过") {
                WorkflowConfirmationDecision::Skip
            } else {
                WorkflowConfirmationDecision::Confirm
            };
            assert_eq!(
                parse_confirmation(text),
                Some(expected),
                "含分隔符的昵称不应吞掉确认命令：{text}"
            );
        }
        // 昵称里出现 `@确认` 字面量时不能被当成命令。
        assert_eq!(parse_confirmation("玩家@确认：你好"), None);
    }

    /// 回归：短命令 + `allow_args` 排在前面时，不能把更长的命令当成自己的参数吞掉。
    #[test]
    fn longer_workflow_command_wins_over_an_earlier_short_prefix() {
        let mut short = workflow();
        short.name = "短命令".to_string();
        short.commands = vec!["测试".to_string()];
        short.allow_args = true;
        let mut long = workflow();
        long.name = "长命令".to_string();
        long.commands = vec!["测试流程".to_string()];
        long.allow_args = false;
        let mut config = config(short);
        config.workflows.push(long);
        let service = CustomWorkflowService::new(config, defaults());

        let parsed = service
            .parse_chat(&envelope("用户", "blue", "@测试流程"))
            .expect("longer command should be claimed");
        assert_eq!(parsed.command.workflow, "长命令", "长命令不能被短前缀劫持");

        let parsed = service
            .parse_chat(&envelope("用户", "blue", "@测试 5"))
            .expect("short command with its own args should still work");
        assert_eq!(parsed.command.workflow, "短命令");
        assert_eq!(parsed.command.args, "5");
    }

    /// 回归：命令入队后热重载关闭总开关，执行入口必须复检 `enabled`。
    #[test]
    fn prepare_rechecks_the_global_switch_after_hot_reload() {
        let shared = Arc::new(RwLock::new(config(workflow())));
        let service = CustomWorkflowService::with_live_config(shared.clone(), defaults());
        assert!(service.prepare(&invocation("3")).is_ok());

        shared.write().unwrap().enabled = false;

        let error = service
            .prepare(&invocation("3"))
            .err()
            .expect("disabled workflow must not be prepared");
        assert!(error.to_string().contains("未启用"), "实际：{error}");
    }

    // ---- AI 聊天：流程目录（ai_catalog）与调用解析（ai_prepare）----

    /// `message_types` 的 AI 口径：空/含 blue → Everyone；只含 pink → FriendOnly；
    /// 只含无法识别的来源 → 不向 AI 开放。
    #[test]
    fn workflow_audience_follows_message_types() {
        let mut value = workflow();
        value.message_types = Vec::new();
        assert_eq!(workflow_audience(&value), Some(WorkflowAudience::Everyone));

        value.message_types = vec!["blue".to_string()];
        assert_eq!(workflow_audience(&value), Some(WorkflowAudience::Everyone));

        value.message_types = vec!["BLUE".to_string()];
        assert_eq!(
            workflow_audience(&value),
            Some(WorkflowAudience::Everyone),
            "来源匹配大小写不敏感"
        );

        value.message_types = vec!["pink".to_string()];
        assert_eq!(
            workflow_audience(&value),
            Some(WorkflowAudience::FriendOnly),
            "只声明 pink 的流程仅好友可用"
        );

        value.message_types = vec!["pink".to_string(), "blue".to_string()];
        assert_eq!(
            workflow_audience(&value),
            Some(WorkflowAudience::Everyone),
            "同时声明 blue 与 pink 时按最宽松的 Everyone"
        );

        value.message_types = vec!["red".to_string()];
        assert_eq!(workflow_audience(&value), None);
    }

    /// 目录只列启用流程；name 为空退回首个命令；description 为空退回 name。
    #[test]
    fn ai_catalog_lists_enabled_workflows_with_descriptions() {
        let mut first = workflow();
        first.name = "点歌流程".to_string();
        first.description = "帮玩家点一首歌".to_string();
        first.commands = vec!["@点歌".to_string(), "song".to_string()];
        first.allow_args = true;
        first.confirm_before_run = true;

        let mut second = workflow();
        second.name = "  ".to_string();
        second.description = String::new();
        second.commands = vec!["@无名命令".to_string()];
        second.message_types = vec!["pink".to_string()];

        let mut disabled = workflow();
        disabled.enabled = false;

        let mut no_commands = workflow();
        no_commands.name = "  ".to_string();
        no_commands.commands = Vec::new();

        let mut config = config(first);
        config.workflows = vec![config.workflows[0].clone(), second, disabled, no_commands];
        let service = CustomWorkflowService::new(config, defaults());

        let catalog = service.ai_catalog();
        assert_eq!(
            catalog.len(),
            2,
            "未启用/无名无命令的流程不进入目录：{catalog:?}"
        );
        assert_eq!(catalog[0].name, "点歌流程");
        assert_eq!(catalog[0].description, "帮玩家点一首歌");
        assert_eq!(catalog[0].commands, vec!["@点歌", "song"]);
        assert!(catalog[0].allow_args);
        assert!(catalog[0].confirm_before_run);
        assert_eq!(catalog[0].audience, WorkflowAudience::Everyone);

        assert_eq!(catalog[1].name, "@无名命令", "name 为空退回首个命令原文");
        assert_eq!(
            catalog[1].description, "@无名命令",
            "description 为空退回 name"
        );
        assert_eq!(catalog[1].audience, WorkflowAudience::FriendOnly);

        // 总开关关闭时目录为空，AI 不应看到任何流程。
        let mut closed = CustomWorkflowConfig::default();
        closed.enabled = false;
        closed.workflows = vec![workflow()];
        let closed_service = CustomWorkflowService::new(closed, defaults());
        assert!(closed_service.ai_catalog().is_empty());
    }

    /// ai_prepare：按流程名或命令词解析；复核开放范围与 allow_args；拒绝未启用/空步骤。
    #[test]
    fn ai_prepare_validates_audience_args_and_enabled_state() {
        let mut value = workflow();
        value.name = "点歌流程".to_string();
        value.commands = vec!["@点歌".to_string(), "song".to_string()];
        value.allow_args = true;
        value.message_types = vec!["blue".to_string()];
        let service = CustomWorkflowService::new(config(value), defaults());

        // 按流程名调用。
        let prepared = service
            .ai_prepare("点歌流程", "晴天", &[WorkflowAudience::Everyone])
            .unwrap();
        assert_eq!(prepared.command.name, "点歌");
        assert_eq!(prepared.command.workflow, "点歌流程");
        assert_eq!(prepared.command.args, "晴天");
        assert_eq!(prepared.raw, "点歌 晴天");
        assert_eq!(prepared.matched, "点歌");

        // 按命令词调用（带/不带 @ 均可），参数空白归一。
        let by_command = service
            .ai_prepare("  @点歌 ", "  晴天  ", &[WorkflowAudience::Everyone])
            .unwrap();
        assert_eq!(by_command.command.workflow, "点歌流程");
        assert_eq!(by_command.command.args, "晴天");
        let by_alias = service
            .ai_prepare("song", "", &[WorkflowAudience::Everyone])
            .unwrap();
        assert_eq!(by_alias.command.args, "");
        assert_eq!(by_alias.raw, "点歌");

        // 不在 allowed 中拒绝；文案与「不存在」相同，避免向非好友泄露 pink 流程存在。
        let denied = service
            .ai_prepare("点歌流程", "", &[WorkflowAudience::FriendOnly])
            .unwrap_err();
        assert!(
            denied.to_string().contains("不存在或未启用"),
            "实际：{denied}"
        );
        assert!(
            !denied.to_string().contains("无权"),
            "不得泄露存在：{denied}"
        );
        let none_allowed = service.ai_prepare("点歌流程", "", &[]).unwrap_err();
        assert!(
            none_allowed.to_string().contains("不存在或未启用"),
            "实际：{none_allowed}"
        );

        // 空目标/不存在/未启用流程拒绝。
        assert!(
            service
                .ai_prepare("  ", "", &[WorkflowAudience::Everyone])
                .is_err()
        );
        assert!(
            service
                .ai_prepare("不存在", "", &[WorkflowAudience::Everyone])
                .is_err()
        );

        // allow_args=false 时传参数拒绝；不传参数可执行。
        let mut no_args = workflow();
        no_args.name = "无参流程".to_string();
        no_args.allow_args = false;
        let no_args_service = CustomWorkflowService::new(config(no_args), defaults());
        let rejected = no_args_service
            .ai_prepare("无参流程", "多出来的参数", &[WorkflowAudience::Everyone])
            .unwrap_err();
        assert!(
            rejected.to_string().contains("不允许参数"),
            "实际：{rejected}"
        );
        assert!(
            no_args_service
                .ai_prepare("无参流程", "  ", &[WorkflowAudience::Everyone])
                .is_ok()
        );

        // 未启用流程按名称调用被拒（find_workflow 只查启用项）。
        let mut disabled = workflow();
        disabled.enabled = false;
        disabled.name = "停用流程".to_string();
        let mut disabled_config = config(workflow());
        disabled_config.workflows.push(disabled);
        let disabled_service = CustomWorkflowService::new(disabled_config, defaults());
        assert!(
            disabled_service
                .ai_prepare("停用流程", "", &[WorkflowAudience::Everyone])
                .is_err()
        );

        // 步骤为空拒绝（即使目录里不会列出，也防手改配置绕过）。
        let mut empty_steps = workflow();
        empty_steps.name = "空步骤".to_string();
        empty_steps.steps = Vec::new();
        let empty_service = CustomWorkflowService::new(config(empty_steps), defaults());
        let rejected = empty_service
            .ai_prepare("空步骤", "", &[WorkflowAudience::Everyone])
            .unwrap_err();
        assert!(
            rejected.to_string().contains("没有步骤"),
            "实际：{rejected}"
        );
    }

    /// 同名命令词按调用形态消歧：带参数只落在 allow_args=true 的流程，
    /// 空参数优先 allow_args=false 的流程；同类多条时用流程名才能区分。
    #[test]
    fn ai_prepare_disambiguates_shared_command_words_by_args() {
        // 两条流程共用命令词「签到」——无参回固定问候，带参回指引。
        let mut plain = workflow();
        plain.name = "大厅签到-无参".to_string();
        plain.commands = vec!["签到".to_string()];
        plain.allow_args = false;
        plain.message_types = vec!["blue".to_string()];
        let mut help = workflow();
        help.name = "大厅签到-带参指引".to_string();
        help.commands = vec!["签到".to_string()];
        help.allow_args = true;
        help.message_types = vec!["blue".to_string()];
        let mut cfg = config(plain);
        cfg.workflows = vec![cfg.workflows[0].clone(), help];
        // 再加一条好友私聊的同名命令：「签到」也应能落到它。
        let mut friend = workflow();
        friend.name = "好友签到".to_string();
        friend.commands = vec!["签到".to_string()];
        friend.allow_args = true;
        friend.message_types = vec!["pink".to_string()];
        cfg.workflows.push(friend);
        let service = CustomWorkflowService::new(cfg, defaults());

        // 空参数（普通成员）：只能落在无参流程，不能把「签到」当带参流程执行。
        let no_args = service
            .ai_prepare("签到", "", &[WorkflowAudience::Everyone])
            .unwrap();
        assert_eq!(no_args.command.workflow, "大厅签到-无参");
        assert_eq!(no_args.command.args, "");
        assert_eq!(no_args.raw, "签到");

        // 带参数（普通成员）：只落在大家都能用的带参流程（blue），不能落到好友流程。
        let with_args = service
            .ai_prepare("签到", "今天", &[WorkflowAudience::Everyone])
            .unwrap();
        assert_eq!(with_args.command.workflow, "大厅签到-带参指引");
        assert_eq!(with_args.command.args, "今天");
        assert_eq!(with_args.raw, "签到 今天");

        // 好友（audiences 含 FriendOnly）带参数：两条带参流程同名歧义 → 必须用流程名。
        let ambiguous = service
            .ai_prepare(
                "签到",
                "今天",
                &[WorkflowAudience::Everyone, WorkflowAudience::FriendOnly],
            )
            .unwrap_err();
        assert!(
            ambiguous.to_string().contains("多个可用流程"),
            "实际：{ambiguous}"
        );
        assert!(
            ambiguous.to_string().contains("大厅签到-带参指引")
                && ambiguous.to_string().contains("好友签到"),
            "错误必须列出候选流程名：{ambiguous}"
        );

        // 用流程名调用始终唯一（流程名含前导 @ 也能匹配）。
        let by_name = service
            .ai_prepare(
                "  @大厅签到-带参指引 ",
                "今天",
                &[WorkflowAudience::Everyone, WorkflowAudience::FriendOnly],
            )
            .unwrap();
        assert_eq!(by_name.command.workflow, "大厅签到-带参指引");
        let friend_by_name = service
            .ai_prepare(
                "好友签到",
                "",
                &[WorkflowAudience::Everyone, WorkflowAudience::FriendOnly],
            )
            .unwrap();
        assert_eq!(friend_by_name.command.workflow, "好友签到");
        assert_eq!(friend_by_name.command.args, "");
    }

    /// 同名命令的边界：带参数却没有可用的带参流程 → 报「不允许参数」；
    /// 同名的两条都是无参流程 → 必须用流程名。
    #[test]
    fn ai_prepare_reports_shared_command_ambiguity_without_args_candidates() {
        let mut first = workflow();
        first.name = "无参一".to_string();
        first.commands = vec!["同名".to_string()];
        first.allow_args = false;
        first.message_types = vec!["blue".to_string()];
        let mut second = workflow();
        second.name = "无参二".to_string();
        second.commands = vec!["同名".to_string()];
        second.allow_args = false;
        second.message_types = vec!["blue".to_string()];
        let mut cfg = config(first);
        cfg.workflows = vec![cfg.workflows[0].clone(), second];
        let service = CustomWorkflowService::new(cfg, defaults());

        // 带参数但没有任何带参流程：按「不允许参数」拒绝，不再落到第一条无参流程。
        let rejected = service
            .ai_prepare("同名", "多余", &[WorkflowAudience::Everyone])
            .unwrap_err();
        assert!(
            rejected.to_string().contains("不允许参数"),
            "实际：{rejected}"
        );
        // 空参数且两条都是无参流程：歧义，报出候选流程名。
        let ambiguous = service
            .ai_prepare("同名", "", &[WorkflowAudience::Everyone])
            .unwrap_err();
        assert!(
            ambiguous.to_string().contains("无参一") && ambiguous.to_string().contains("无参二"),
            "实际：{ambiguous}"
        );
        assert!(
            service
                .ai_prepare("无参二", "", &[WorkflowAudience::Everyone])
                .is_ok()
        );
    }

    /// 只有一条带参流程共用命令时，空参数也允许调用它（与原行为一致）。
    #[test]
    fn ai_prepare_allows_arg_capable_only_workflow_without_args() {
        let mut value = workflow();
        value.name = "唯一带参".to_string();
        value.commands = vec!["同名".to_string()];
        value.allow_args = true;
        value.message_types = vec!["blue".to_string()];
        let service = CustomWorkflowService::new(config(value), defaults());
        let prepared = service
            .ai_prepare("同名", "", &[WorkflowAudience::Everyone])
            .unwrap();
        assert_eq!(prepared.command.workflow, "唯一带参");
        assert_eq!(prepared.command.args, "");
    }

    /// 总开关关闭时 ai_prepare 同样拒绝（热重载后也不放宽）。
    #[test]
    fn ai_prepare_rechecks_the_global_switch_after_hot_reload() {
        let shared = Arc::new(RwLock::new(config(workflow())));
        let service = CustomWorkflowService::with_live_config(shared.clone(), defaults());
        assert!(
            service
                .ai_prepare("example", "3", &[WorkflowAudience::Everyone])
                .is_ok()
        );
        shared.write().unwrap().enabled = false;
        let error = service
            .ai_prepare("example", "3", &[WorkflowAudience::Everyone])
            .unwrap_err();
        assert!(error.to_string().contains("未启用"), "实际：{error}");
    }

    /// 从 `ai_prepare` 的返回构造 AI 路径的 invocation（带原始选择快照）。
    fn ai_invocation(
        service: &CustomWorkflowService,
        target: &str,
        args: &str,
        allowed: &[WorkflowAudience],
    ) -> CustomWorkflowInvocation {
        let prepared = service.ai_prepare(target, args, allowed).unwrap();
        CustomWorkflowInvocation {
            command: prepared.command,
            username: "用户".to_string(),
            actor_display: String::new(),
            message_type: "blue".to_string(),
            user_command: prepared.raw,
            ai: Some(AiWorkflowSelection {
                target: target.to_string(),
                args: args.to_string(),
                allowed: allowed.to_vec(),
            }),
        }
    }

    /// P0 回归：流程 A 的流程名恰好是更靠前流程 B 的命令词。
    ///
    /// `ai_prepare` 按流程名精确命中 A，旧实现在 `prepare` 里改用 `find_workflow`
    /// 按列表顺序取第一条 name/command 命中 → 命中排在前面的 B，校验 A 却执行 B。
    #[test]
    fn ai_execute_does_not_execute_a_different_workflow_than_the_one_validated() {
        let mut a = workflow();
        a.name = "签到".to_string();
        a.commands = vec!["签到A".to_string()];
        a.allow_args = true;
        a.message_types = vec!["blue".to_string()];
        a.success_message = "执行了A".to_string();
        let mut b = workflow();
        b.name = "别的东西".to_string();
        b.commands = vec!["签到".to_string()];
        b.allow_args = false;
        b.message_types = vec!["pink".to_string()];
        b.success_message = "执行了B".to_string();
        let mut cfg = config(b);
        cfg.workflows.push(a);
        let service = CustomWorkflowService::new(cfg, defaults());

        // 普通大厅成员（只能 Everyone）：按流程名「签到」应命中 A，而不是被排在前面的 B 劫持。
        let invocation = ai_invocation(&service, "签到", "参数", &[WorkflowAudience::Everyone]);
        let mut port = RecordingPort::new(FreshMessageOutcome::Timeout);
        let completion = service.execute(&invocation, &mut port).unwrap();
        assert_eq!(completion, WorkflowCompletion::Completed);
        assert!(
            port.events
                .iter()
                .any(|event| event.contains("action-plan:签到:")),
            "必须执行被校验的流程 A：{:?}",
            port.events
        );
        assert!(
            !port.events.iter().any(|event| event.contains("执行了B")),
            "不得执行排在前面的流程 B：{:?}",
            port.events
        );
        // success_message 用 A 的。
        assert!(
            port.events.iter().any(|event| event == "send:执行了A"),
            "{:?}",
            port.events
        );
    }

    /// P0 回归：被选流程流程名为空（workflow_name 退回命令词）时，
    /// `prepare` 不能命中更靠前的同命令词流程。
    #[test]
    fn ai_execute_handles_empty_workflow_name_without_falling_back_to_first_match() {
        let mut first = workflow();
        first.name = "前置同名".to_string();
        first.commands = vec!["同词".to_string()];
        first.allow_args = false;
        first.message_types = vec!["pink".to_string()];
        let mut second = workflow();
        second.name = String::new();
        second.commands = vec!["同词".to_string()];
        second.allow_args = true;
        second.message_types = vec!["blue".to_string()];
        let mut cfg = config(first);
        cfg.workflows.push(second);
        let service = CustomWorkflowService::new(cfg, defaults());

        // 普通成员带参数：按命令词只能落到 blue 的 second（allow_args=true）。
        let invocation = ai_invocation(&service, "同词", "带参", &[WorkflowAudience::Everyone]);
        let mut port = RecordingPort::new(FreshMessageOutcome::Timeout);
        service.execute(&invocation, &mut port).unwrap();
        assert!(
            port.events
                .iter()
                .any(|event| event.contains("action-plan:同词:")),
            "{:?}",
            port.events
        );
        // 第一条 pink 流程不应被执行（否则就是「校验 A、执行 B」）。
        let first_events: Vec<&String> = port
            .events
            .iter()
            .filter(|event| event.contains("前置同名"))
            .collect();
        assert!(first_events.is_empty(), "{:?}", port.events);
    }

    /// 热重载把被选流程改回 pink（不在 allowed）后，`prepare` 必须拒绝执行。
    #[test]
    fn ai_execute_rechecks_audience_against_live_config() {
        let mut value = workflow();
        value.name = "签到".to_string();
        value.commands = vec!["签到".to_string()];
        value.message_types = vec!["blue".to_string()];
        let shared = Arc::new(RwLock::new(config(value)));
        let service = CustomWorkflowService::with_live_config(shared.clone(), defaults());
        let invocation = ai_invocation(&service, "签到", "", &[WorkflowAudience::Everyone]);

        shared.write().unwrap().workflows[0].message_types = vec!["pink".to_string()];
        let mut port = RecordingPort::new(FreshMessageOutcome::Timeout);
        let error = service.execute(&invocation, &mut port).unwrap_err();
        assert!(
            error.to_string().contains("不存在或未启用"),
            "实际：{error}"
        );
        assert!(port.events.is_empty(), "{:?}", port.events);
    }

    /// 热重载把被选流程改名为别的流程（或替换了定义）后，AI 调用必须拒绝而不是执行新定义。
    #[test]
    fn ai_execute_rejects_when_selected_workflow_changed_between_prepare_and_execute() {
        let mut value = workflow();
        value.name = "签到".to_string();
        value.commands = vec!["签到".to_string()];
        let shared = Arc::new(RwLock::new(config(value)));
        let service = CustomWorkflowService::with_live_config(shared.clone(), defaults());
        let invocation = ai_invocation(&service, "签到", "", &[WorkflowAudience::Everyone]);

        // 配置被替换：原流程改名（按原名已找不到），不得退回去执行别的同名/同命令词流程。
        shared.write().unwrap().workflows[0].name = "签到改名".to_string();
        shared.write().unwrap().workflows[0].commands = vec!["签到改名".to_string()];
        let mut port = RecordingPort::new(FreshMessageOutcome::Timeout);
        let error = service.execute(&invocation, &mut port).unwrap_err();
        assert!(
            error.to_string().contains("not found")
                || error.to_string().contains("不存在")
                || error.to_string().contains("配置已变化"),
            "实际：{error}"
        );
        assert!(port.events.is_empty(), "{:?}", port.events);

        // 同名流程的步骤被热重载替换成另一套：解析到的流程名不变，但按实时定义
        // 重新构造的 plan 必须用新步骤（不能继续执行旧 plan 的快照）。
        let mut before = workflow();
        before.name = "签到".to_string();
        before.commands = vec!["签到".to_string()];
        before.steps = vec![step("key")];
        let shared = Arc::new(RwLock::new(config(before)));
        let service = CustomWorkflowService::with_live_config(shared.clone(), defaults());
        let invocation = ai_invocation(&service, "签到", "", &[WorkflowAudience::Everyone]);
        shared.write().unwrap().workflows[0].steps = vec![step("wait"), step("key")];
        shared.write().unwrap().workflows[0].steps[0].wait_ms = Some(5);
        let mut port = RecordingPort::new(FreshMessageOutcome::Timeout);
        service.execute(&invocation, &mut port).unwrap();
        assert!(
            port.events
                .iter()
                .any(|event| event.contains("action-plan:签到:wait,press_key")),
            "执行前应按实时配置重新 prepare：{:?}",
            port.events
        );
    }

    /// 普通聊天路径（ai: None）仍按 `command.workflow` 用 find_workflow 解析，不受影响。
    #[test]
    fn chat_path_without_ai_selection_still_resolves_by_workflow_name() {
        let service = CustomWorkflowService::new(config(workflow()), defaults());
        let mut port = RecordingPort::new(FreshMessageOutcome::Timeout);
        let completion = service.execute(&invocation("3"), &mut port).unwrap();
        assert_eq!(completion, WorkflowCompletion::Completed);
        assert!(
            port.events
                .iter()
                .any(|event| event.contains("action-plan:example:"))
        );
    }

    /// 名称长度校验：流程名/命令词超过 60 字（折叠空白后计）必须在校验阶段拒绝；
    /// 60 字边界允许；带前导 `@` 的命令词按去掉 `@` 后计长。
    #[test]
    fn configuration_rejects_overlong_workflow_identifiers() {
        let mut value = workflow();
        value.name = "名".repeat(MAX_WORKFLOW_IDENT_CHARS + 1);
        let error = config(value).validate().unwrap_err();
        assert!(error.to_string().contains("超过 60 字"), "实际：{error}");

        let mut value = workflow();
        value.commands = vec![format!("@{}", "令".repeat(MAX_WORKFLOW_IDENT_CHARS + 1))];
        let error = config(value).validate().unwrap_err();
        assert!(
            error.to_string().contains("命令词超过 60 字"),
            "实际：{error}"
        );

        // 60 字边界允许；连续空白折叠后不超过 60 也允许。
        let mut ok = workflow();
        ok.name = "名".repeat(MAX_WORKFLOW_IDENT_CHARS);
        assert!(config(ok).validate().is_ok());
        let mut spaced = workflow();
        spaced.name = format!(
            "名{}  {}",
            " ".repeat(3),
            "名".repeat(MAX_WORKFLOW_IDENT_CHARS - 2)
        );
        assert_eq!(
            collapse_single_line(&spaced.name).chars().count(),
            MAX_WORKFLOW_IDENT_CHARS
        );
        assert!(config(spaced).validate().is_ok(), "折叠空白后 60 字应允许");
    }

    /// 名称匹配与清单渲染同口径：内部连续空白/制表符折叠后仍能命中。
    #[test]
    fn normalize_name_collapses_inner_whitespace_and_at_prefix() {
        assert_eq!(normalize_name("  @大厅  流程\tA "), "大厅 流程 a");
        assert_eq!(normalize_name("大厅 流程 a"), "大厅 流程 a");
        assert_eq!(normalize_name("A｜B"), "a b");
    }
}
