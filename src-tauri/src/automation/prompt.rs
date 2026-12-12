//! Prompt assembly for scheduled prompt tasks: renders the task's referenced
//! skills (with target placeholders) and prepends them to the task's own prompt
//! text. Pure — fully unit-testable.

use super::skill::{render_skill_prompt_with_options, sanitize_slug, try_sanitize_slug};
use super::types::{ScheduledTask, Skill};
use std::collections::HashMap;

/// Assemble target placeholder context for a live SSH session or DB connection.
pub async fn target_context(
    sessions: &crate::ssh::manager::SessionManager,
    target: &str,
) -> HashMap<String, String> {
    target_context_with_meta(sessions, target, None, None).await
}

/// Enriched target context accepting optional human-friendly `target_name` and
/// `engine` label (e.g. `starrocks`, `dameng`, `oracle`, `postgres`, `ssh`).
pub async fn target_context_with_meta(
    sessions: &crate::ssh::manager::SessionManager,
    target: &str,
    target_name: Option<&str>,
    engine: Option<&str>,
) -> HashMap<String, String> {
    let mut context = HashMap::new();
    let display_target = target_name.map(str::trim).filter(|s| !s.is_empty());

    if let Some(session) = sessions.get(target).await {
        let guard = session.lock().await;
        context.insert("host".into(), guard.host.clone());
        context.insert("user".into(), guard.user.clone());
        let label = display_target.unwrap_or(&guard.host);
        let target_slug = display_target
            .and_then(try_sanitize_slug)
            .or_else(|| try_sanitize_slug(&guard.host))
            .or_else(|| try_sanitize_slug(target))
            .unwrap_or_else(|| "target".into());
        context.insert("target".into(), label.into());
        context.insert("targetSlug".into(), target_slug);
        context.insert(
            "engine".into(),
            engine
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("ssh")
                .into(),
        );
    } else if !target.is_empty() {
        let label = display_target.unwrap_or(target);
        let target_slug = display_target
            .and_then(try_sanitize_slug)
            .or_else(|| try_sanitize_slug(target))
            .unwrap_or_else(|| "target".into());
        context.insert("db".into(), label.into());
        context.insert("host".into(), label.into());
        context.insert("target".into(), label.into());
        context.insert("targetSlug".into(), target_slug);
        if let Some(eng) = engine.map(str::trim).filter(|s| !s.is_empty()) {
            context.insert("engine".into(), eng.into());
        }
    } else if let Some(label) = display_target {
        context.insert("db".into(), label.into());
        context.insert("host".into(), label.into());
        context.insert("target".into(), label.into());
        context.insert("targetSlug".into(), sanitize_slug(label));
        if let Some(eng) = engine.map(str::trim).filter(|s| !s.is_empty()) {
            context.insert("engine".into(), eng.into());
        }
    }

    let now = chrono::Local::now();
    context.insert("timestamp".into(), now.format("%Y%m%d-%H%M%S").to_string());
    context.insert("date".into(), now.format("%Y-%m-%d").to_string());
    context
}

/// Assemble the user-message prompt for a scheduled prompt task. Enabled skills
/// render their template against `ctx` (host/db/engine/timestamp placeholders)
/// and are joined before the task's own prompt. Unattended scheduled tasks run
/// in text-only Manual mode without local file tools, so workspace report
/// write instructions are suppressed here.
pub fn build_user_prompt(
    task: &ScheduledTask,
    skills: &[Skill],
    ctx: &HashMap<String, String>,
) -> String {
    let mut parts: Vec<String> = Vec::new();
    for skill in skills {
        if skill.enabled
            && skill.owner_id == task.owner_id
            && (skill.scope == super::SkillScope::Global
                || (skill.target_ref.is_some() && skill.target_ref == task.target_ref))
        {
            let rendered = render_skill_prompt_with_options(skill, ctx, false)
                .trim()
                .to_string();
            if !rendered.is_empty() {
                parts.push(rendered);
            }
        }
    }
    if let Some(prompt) = task
        .prompt
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
    {
        parts.push(prompt.to_string());
    }
    parts.join("\n\n")
}
