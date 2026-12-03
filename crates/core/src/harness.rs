//! Shared harness projection names and pass outcomes.

use crate::config_model::Vendor;

pub(crate) mod agents;
pub(crate) mod copies;
pub(crate) mod drift;
pub(crate) mod init_steps;
pub(crate) mod skill_copy;
pub(crate) mod skill_guard;
pub(crate) mod skills;

pub(crate) const HARNESSES: [Vendor; 3] = [Vendor::Claude, Vendor::Codex, Vendor::Opencode];

pub(crate) fn skills_dir(vendor: Vendor) -> &'static str {
    match vendor {
        Vendor::Claude => ".claude/skills",
        Vendor::Codex => ".codex/skills",
        Vendor::Opencode => ".opencode/skill",
    }
}

pub(crate) fn agents_dir(vendor: Vendor) -> &'static str {
    match vendor {
        Vendor::Claude => ".claude/agents",
        Vendor::Codex => ".codex/agents",
        Vendor::Opencode => ".opencode/agent",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Install {
    Link,
    Copy,
}

pub(crate) fn install(vendor: Vendor) -> Install {
    match vendor {
        Vendor::Claude | Vendor::Codex => Install::Link,
        Vendor::Opencode => Install::Copy,
    }
}

pub(crate) fn owned(name: &str, prefix: &str) -> bool {
    if name.contains(".winter-staging-") {
        return name
            .strip_prefix(prefix)
            .is_some_and(|suffix| suffix.starts_with("-.winter-staging-"));
    }
    name == prefix
        || name
            .strip_prefix(prefix)
            .is_some_and(|suffix| suffix.starts_with('-'))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PassOutcome {
    Done,
    Failed,
    Abandoned,
}

pub enum RetractOutcome {
    Done,
    Failed,
    Stopped,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn harnesses_and_installation() {
        assert_eq!(HARNESSES, [Vendor::Claude, Vendor::Codex, Vendor::Opencode]);
        assert_eq!(
            HARNESSES.map(skills_dir),
            [".claude/skills", ".codex/skills", ".opencode/skill"]
        );
        assert_eq!(
            HARNESSES.map(agents_dir),
            [".claude/agents", ".codex/agents", ".opencode/agent"]
        );
        assert_eq!(
            HARNESSES.map(install),
            [Install::Link, Install::Link, Install::Copy]
        );
    }

    #[test]
    fn ownership_respects_staging_prefixes() {
        for (name, prefix, expected) in [
            ("kit", "kit", true),
            ("kit-a", "kit", true),
            ("kitx", "kit", false),
            ("ki", "kit", false),
            ("kit-.winter-staging-ab12", "kit", true),
            ("kit-x-.winter-staging-ab12", "kit", false),
            ("kit-x-.winter-staging-ab12", "kit-x", true),
        ] {
            assert_eq!(owned(name, prefix), expected, "{name}, {prefix}");
        }
    }
}
