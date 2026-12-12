//! Automation workbench: scheduled tasks, skills, and external MCP connections.
//!
//! Three domain repositories (tasks / skills / MCP connections) live here once
//! and are shared by the desktop head (Tauri commands) and the server head. All
//! owner-scoping happens inside the store; transport layers only ever inject
//! `owner_id` and never trust a client-supplied one.

pub mod builtin_skills;
pub mod commands;
pub mod composite;
pub mod dispatcher;
pub mod history;
pub mod mcp_client;
pub mod mcp_router;
pub mod prompt;
pub mod repo;
pub mod runs;
pub mod scheduler;
pub mod skill;
pub mod task_router;
pub mod types;
pub mod web_search;

pub use composite::CompositeRouter;
pub use history::{PromptHistoryEntry, PromptHistoryStore, PromptOutcome, PromptSource};
pub use mcp_router::McpRouter;
pub use prompt::build_user_prompt;
pub use repo::AutomationStore;
pub use scheduler::{cron_matches, should_fire, Scheduler, TaskDispatcher};
pub use skill::{
    install_skill, new_skill_from_import, parse_skill_json, parse_skill_markdown, parse_skill_pack,
    render_skill_prompt, render_skill_prompt_with_options, render_template, sanitize_slug,
    try_sanitize_slug, SkillImport,
};
pub use task_router::TaskRouter;
pub use types::{
    AutomationError, McpAuth, McpConnection, McpStatus, McpTransport, ScheduledTask, Skill,
    SkillCategory, SkillRisk, SkillScope, SkillSource, SkillTargetKind, TaskKind, TaskPolicy,
    TaskTrigger,
};
