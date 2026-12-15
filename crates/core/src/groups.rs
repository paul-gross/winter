//! The groups of the command tree: the directories a command file may sit in, and how help describes each.

/// A node of the command tree that can hold commands.
pub(crate) struct Group {
    pub name: &'static str,
    pub about: &'static str,
    /// Whether a command file at the group's own path supplies arguments and a run function.
    pub runnable: bool,
}

pub(crate) const GROUPS: [Group; 6] = [
    Group {
        name: "env",
        about: "Manage feature environments",
        runnable: false,
    },
    Group {
        name: "inspect",
        about: "Inspect workspace paths, configuration, and state",
        runnable: false,
    },
    Group {
        name: "provision",
        about: "Provision feature environments",
        runnable: true,
    },
    Group {
        name: "repo",
        about: "Manage the repositories of the workspace",
        runnable: false,
    },
    Group {
        name: "service",
        about: "Start, stop and inspect services",
        runnable: false,
    },
    Group {
        name: "standalone",
        about: "Manage standalone repositories",
        runnable: false,
    },
];

/// The group named `name`, or `None` when no group has that name.
pub(crate) fn find(name: &str) -> Option<&'static Group> {
    GROUPS.iter().find(|group| group.name == name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_groups_are_the_directories_discovery_allows() {
        let names: Vec<&str> = GROUPS.iter().map(|group| group.name).collect();

        assert_eq!(names, crate::discover::GROUPS);
    }

    #[test]
    fn a_group_is_found_by_its_name_only() {
        assert_eq!(find("env").map(|group| group.name), Some("env"));
        assert!(find("ws").is_none());
        assert!(find("agents").is_none());
        assert!(find("ext").is_none());
    }
}
