//! Skill acquisition and template rendering.
//!
//! P0 supports two acquisition paths: importing a local skill pack (JSON) and
//! installing from a URL the user typed. A skill pack is a small JSON document:
//!
//! ```json
//! { "name": "数据库巡检", "promptTemplate": "检查 {{db}} 的健康状态", "riskPolicy": "readonly" }
//! ```
//!
//! `riskPolicy` defaults to `readonly`. Placeholders like `{{host}}` / `{{db}}`
//! are substituted at render time with the turn's target context.

use super::types::{
    AutomationError, Skill, SkillCategory, SkillRisk, SkillScope, SkillSource, SkillTargetKind,
};
use rand::RngExt as _;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// The parsed, transport-neutral body of a skill pack.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillImport {
    pub name: String,
    pub prompt_template: String,
    #[serde(default = "default_risk")]
    pub risk_policy: SkillRisk,
    #[serde(default)]
    pub slug: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub name_en: Option<String>,
    #[serde(default)]
    pub description_en: Option<String>,
    #[serde(default)]
    pub category: Option<SkillCategory>,
    #[serde(default)]
    pub target_kind: SkillTargetKind,
    #[serde(default)]
    pub engines: Vec<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub save_report: bool,
}

fn default_risk() -> SkillRisk {
    SkillRisk::Readonly
}

/// Parse a JSON skill pack. Rejects packs without a name or template.
pub fn parse_skill_json(bytes: &[u8]) -> Result<SkillImport, AutomationError> {
    let imp: SkillImport = serde_json::from_slice(bytes)
        .map_err(|e| AutomationError::Invalid(format!("invalid skill JSON: {e}")))?;
    validate_import(imp)
}

fn strip_yaml_quotes(value: &str) -> &str {
    let trimmed = value.trim();
    if trimmed.len() >= 2
        && ((trimmed.starts_with('"') && trimmed.ends_with('"'))
            || (trimmed.starts_with('\'') && trimmed.ends_with('\'')))
    {
        &trimmed[1..trimmed.len() - 1]
    } else {
        trimmed
    }
}

/// Split optional leading YAML frontmatter (`--- ... ---`) from the body.
fn split_frontmatter(text: &str) -> (Option<&str>, &str) {
    let trimmed = text.trim_start_matches('\u{feff}');
    let Some(after_open) = trimmed
        .strip_prefix("---\r\n")
        .or_else(|| trimmed.strip_prefix("---\n"))
    else {
        return (None, text);
    };
    let mut offset = 0;
    for line in after_open.split_inclusive('\n') {
        let bare = line.trim_end_matches(['\r', '\n']).trim();
        if bare == "---" {
            let fm = &after_open[..offset];
            let body = &after_open[offset + line.len()..];
            return (Some(fm), body);
        }
        offset += line.len();
    }
    (None, text)
}

/// Parse a Markdown skill pack: leading YAML frontmatter (`--- ... ---`) may
/// supply `name:`, `slug:`, `description:`, `saveReport:`; otherwise the first
/// `# Name` heading in the body becomes the name, and the full text becomes
/// the prompt template.
pub fn parse_skill_markdown(text: &str) -> Result<SkillImport, AutomationError> {
    let (frontmatter, body_part) = split_frontmatter(text);
    let mut name = String::new();
    let mut slug = String::new();
    let mut description = String::new();
    let mut save_report: Option<bool> = None;

    if let Some(fm) = frontmatter {
        for line in fm.lines() {
            let t = line.trim();
            if name.is_empty() {
                if let Some(rest) = t.strip_prefix("name:") {
                    name = strip_yaml_quotes(rest).to_string();
                    continue;
                }
            }
            if slug.is_empty() {
                if let Some(rest) = t.strip_prefix("slug:") {
                    slug = strip_yaml_quotes(rest).to_string();
                    continue;
                }
            }
            if description.is_empty() {
                if let Some(rest) = t.strip_prefix("description:") {
                    description = strip_yaml_quotes(rest).to_string();
                    continue;
                }
            }
            if save_report.is_none() {
                if let Some(rest) = t.strip_prefix("saveReport:") {
                    save_report = Some(strip_yaml_quotes(rest).eq_ignore_ascii_case("true"));
                }
            }
        }
    }

    if name.is_empty() {
        for line in body_part.lines() {
            let t = line.trim();
            if let Some(rest) = t.strip_prefix("# ") {
                name = rest.trim().to_string();
                break;
            }
        }
    }

    let body = text.trim();
    if name.is_empty() {
        return Err(AutomationError::Invalid(
            "markdown skill needs a '# Name' heading or 'name:' frontmatter".into(),
        ));
    }
    validate_import(SkillImport {
        name,
        prompt_template: body.to_string(),
        risk_policy: SkillRisk::Readonly,
        slug,
        description,
        name_en: None,
        description_en: None,
        category: None,
        target_kind: SkillTargetKind::Any,
        engines: Vec::new(),
        tags: Vec::new(),
        save_report: save_report.unwrap_or(false),
    })
}

/// Auto-detect JSON vs Markdown skill packs.
pub fn parse_skill_pack(bytes: &[u8]) -> Result<SkillImport, AutomationError> {
    let text = String::from_utf8_lossy(bytes);
    let trimmed = text.trim_start();
    if trimmed.starts_with('{') {
        parse_skill_json(bytes)
    } else {
        parse_skill_markdown(&text)
    }
}

fn validate_import(mut imp: SkillImport) -> Result<SkillImport, AutomationError> {
    if imp.name.trim().is_empty() {
        return Err(AutomationError::Invalid("skill name is required".into()));
    }
    if imp.prompt_template.trim().is_empty() {
        return Err(AutomationError::Invalid(
            "skill prompt_template is required".into(),
        ));
    }
    let trimmed_slug = imp.slug.trim();
    imp.slug = if trimmed_slug.is_empty() {
        String::new()
    } else {
        sanitize_slug(trimmed_slug)
    };
    Ok(imp)
}

/// Substitute `{{key}}` placeholders from `ctx` in a deterministic single pass.
/// Replaced values are never re-scanned (preventing second-order placeholder
/// expansion), and unknown placeholders are left untouched.
pub fn render_template(template: &str, ctx: &HashMap<String, String>) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find("{{") {
        out.push_str(&rest[..open]);
        let after_open = &rest[open + 2..];
        if let Some(close) = after_open.find("}}") {
            let candidate = &after_open[..close];
            if let Some(nested_open) = candidate.find("{{") {
                out.push_str(&rest[open..open + 2 + nested_open]);
                rest = &after_open[nested_open..];
                continue;
            }
            if let Some(value) = ctx.get(candidate) {
                out.push_str(value);
            } else {
                out.push_str("{{");
                out.push_str(candidate);
                out.push_str("}}");
            }
            rest = &after_open[close + 2..];
        } else {
            out.push_str(&rest[open..]);
            rest = "";
            break;
        }
    }
    out.push_str(rest);
    out
}

fn is_windows_reserved_name(s: &str) -> bool {
    matches!(
        s.to_ascii_uppercase().as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

/// Try to turn an arbitrary connection/host/skill label into a safe relative
/// path component (`[a-z0-9-]`, max 48 chars, never Windows-reserved). Returns
/// `None` if no ASCII alphanumeric characters are present.
pub fn try_sanitize_slug(raw: &str) -> Option<String> {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
        if out.len() >= 48 {
            break;
        }
    }
    let trimmed = out.trim_matches('-').to_string();
    if trimmed.is_empty() {
        None
    } else if is_windows_reserved_name(&trimmed) {
        Some(format!("target-{trimmed}"))
    } else {
        Some(trimmed)
    }
}

/// Turn an arbitrary connection/host/skill label into a safe relative-path
/// component (`[a-z0-9-]`, max 48 chars, never empty or Windows-reserved).
pub fn sanitize_slug(raw: &str) -> String {
    try_sanitize_slug(raw).unwrap_or_else(|| "target".into())
}

/// Render a full skill instruction block, injecting `{{slug}}` / safe filename
/// placeholders and optionally appending the dual-output workspace report
/// contract whenever `skill.save_report && allow_local_report`.
pub fn render_skill_prompt_with_options(
    skill: &Skill,
    ctx: &HashMap<String, String>,
    allow_local_report: bool,
) -> String {
    let mut full_ctx = ctx.clone();
    let slug = if skill.slug.trim().is_empty() {
        sanitize_slug(&skill.id)
    } else {
        sanitize_slug(&skill.slug)
    };
    // Always enforce the sanitized skill slug; never allow caller ctx["slug"] to override it.
    full_ctx.insert("slug".into(), slug.clone());

    let non_empty = |key: &str| {
        ctx.get(key)
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };

    let target_slug = full_ctx
        .get("targetSlug")
        .and_then(|s| try_sanitize_slug(s))
        .or_else(|| full_ctx.get("target").and_then(|s| try_sanitize_slug(s)))
        .or_else(|| full_ctx.get("host").and_then(|s| try_sanitize_slug(s)))
        .or_else(|| full_ctx.get("db").and_then(|s| try_sanitize_slug(s)))
        .unwrap_or_else(|| "target".into());
    full_ctx.insert("targetSlug".into(), target_slug.clone());

    let target_val = non_empty("target")
        .or_else(|| non_empty("host"))
        .or_else(|| non_empty("db"))
        .unwrap_or_else(|| "当前目标".into());
    let host_val = non_empty("host").unwrap_or_else(|| target_val.clone());
    let db_val = non_empty("db").unwrap_or_else(|| target_val.clone());
    let engine_val = non_empty("engine").unwrap_or_else(|| match skill.target_kind {
        SkillTargetKind::Ssh => "ssh".into(),
        _ => "auto".into(),
    });
    full_ctx.insert("target".into(), target_val);
    full_ctx.insert("host".into(), host_val);
    full_ctx.insert("db".into(), db_val);
    full_ctx.insert("engine".into(), engine_val);

    let now = chrono::Local::now();
    let timestamp = full_ctx
        .get("timestamp")
        .cloned()
        .filter(|s| {
            !s.is_empty()
                && s.len() <= 32
                && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
        .unwrap_or_else(|| now.format("%Y%m%d-%H%M%S").to_string());
    full_ctx.insert("timestamp".into(), timestamp.clone());
    if non_empty("date").is_none() {
        full_ctx.insert("date".into(), now.format("%Y-%m-%d").to_string());
    }

    let mut rendered = render_template(&skill.prompt_template, &full_ctx)
        .trim()
        .to_string();

    if skill.save_report && allow_local_report {
        let report_path = format!("inspections/{slug}-{target_slug}-{timestamp}.md");
        rendered.push_str(&format!(
            "\n\n## 输出与报告落盘要求（双输出）\n\
             1. **聊天区输出（必选）**：在聊天区输出本次巡检/审计的结构化结论，包含总体健康状态或评分、核心指标摘要表（实测值 vs 阈值）、异常项与原始证据链、按优先级排序的处置建议。\n\
             2. **保存至 Catio Agent 工作区（显式请求）**：获取真实观测/查询结果后，请使用 `local_write_file` 工具（`mode: \"create\"`），将本次**完整、详细的 Markdown 报告**显式保存到相对路径 `{report_path}`。完整报告需包含巡检目标、时间、覆盖率、逐项原始观测摘要、失败/受限说明与可执行建议；严禁写入任何密码、私钥、Token 或敏感业务明细数据。\n\
             3. **工具边界与降级**：切勿在远端 SSH 终端中用 shell 命令模拟写本机报告；仅在 `local_write_file` 返回成功后，在聊天区结尾注明报告路径 `{report_path}`。若当前会话尚未获得实时观测结果（例如无数据库查询工具的纯控制台模式），请先输出可直接执行的只读诊断 SQL/命令，待获取真实结果后再落盘，切勿写入空模板或编造数据；若未提供 `local_write_file`（尚未配置 Catio Agent 工作区或处于手动执行模式），不要虚构已保存状态，直接在聊天区输出完整报告并提醒用户在「设置 → AI 工作区」中配置目录。"
        ));
    }
    rendered
}

/// Render a full skill instruction block for interactive chat turns (dual
/// workspace report enabled when `skill.save_report` is true).
pub fn render_skill_prompt(skill: &Skill, ctx: &HashMap<String, String>) -> String {
    render_skill_prompt_with_options(skill, ctx, true)
}

/// Build a new `Skill` (version 1, enabled) from an imported pack.
pub fn new_skill_from_import(
    imp: &SkillImport,
    scope: SkillScope,
    target_ref: Option<String>,
    source: SkillSource,
    owner_id: &str,
) -> Skill {
    Skill {
        id: format!("skill-{}", rand::rng().random::<u64>()),
        name: imp.name.clone(),
        scope,
        target_ref,
        prompt_template: imp.prompt_template.clone(),
        risk_policy: imp.risk_policy.clone(),
        source,
        version: 1,
        enabled: true,
        owner_id: owner_id.to_string(),
        slug: imp.slug.clone(),
        description: imp.description.clone(),
        name_en: imp.name_en.clone(),
        description_en: imp.description_en.clone(),
        category: imp.category,
        target_kind: imp.target_kind,
        engines: imp.engines.clone(),
        tags: imp.tags.clone(),
        save_report: imp.save_report,
    }
}

/// Download a skill pack from `url` and build a `Skill`. P0 treats HTTP 4xx/5xx
/// and unparseable bodies as failures (no silent fallback).
pub async fn install_skill(
    http: &reqwest::Client,
    url: &str,
    scope: SkillScope,
    target_ref: Option<String>,
    owner_id: &str,
) -> Result<Skill, AutomationError> {
    let resp = http
        .get(url)
        .send()
        .await
        .map_err(|e| AutomationError::Network(e.to_string()))?;
    if resp.status().is_client_error() || resp.status().is_server_error() {
        return Err(AutomationError::Network(format!(
            "skill download failed: {}",
            resp.status()
        )));
    }
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| AutomationError::Network(e.to_string()))?
        .to_vec();
    let imp = parse_skill_json(&bytes)?;
    Ok(new_skill_from_import(
        &imp,
        scope,
        target_ref,
        SkillSource::Url {
            url: url.to_string(),
        },
        owner_id,
    ))
}
