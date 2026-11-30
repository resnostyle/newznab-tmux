use nntmux_core::db::RunToggles;

/// A unit of indexing work and the admin switch that gates it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    GroupsUpdate,
    Binaries,
    Backfill,
    Releases,
    /// `releases --collection-stages-only`: stages 1-3 of the releases pass.
    ReleaseCollections,
    PartRepair,
}

impl Role {
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::GroupsUpdate => "groups-update",
            Self::Binaries => "binaries",
            Self::Backfill => "backfill",
            Self::Releases => "releases",
            Self::ReleaseCollections => "releases-collection-stages",
            Self::PartRepair => "part-repair",
        }
    }

    /// `groups-update` and `part-repair` are helpers of the binaries and backfill
    /// loops in PHP, so they follow the binaries switch.
    #[must_use]
    pub fn enabled(self, toggles: &RunToggles) -> bool {
        match self {
            Self::GroupsUpdate | Self::Binaries | Self::PartRepair => toggles.binaries_enabled,
            Self::Backfill => toggles.backfill_enabled(),
            Self::Releases | Self::ReleaseCollections => toggles.releases_enabled,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn toggles(binaries: bool, backfill_mode: u8, releases: bool) -> RunToggles {
        RunToggles {
            binaries_enabled: binaries,
            backfill_mode,
            releases_enabled: releases,
        }
    }

    #[test]
    fn roles_follow_their_admin_switch() {
        let only_binaries = toggles(true, 0, false);
        assert!(Role::Binaries.enabled(&only_binaries));
        assert!(Role::GroupsUpdate.enabled(&only_binaries));
        assert!(Role::PartRepair.enabled(&only_binaries));
        assert!(!Role::Backfill.enabled(&only_binaries));
        assert!(!Role::Releases.enabled(&only_binaries));
        assert!(!Role::ReleaseCollections.enabled(&only_binaries));
    }

    #[test]
    fn the_collection_stages_follow_the_releases_switch() {
        assert!(Role::ReleaseCollections.enabled(&toggles(false, 0, true)));
    }

    #[test]
    fn both_backfill_modes_enable_backfill() {
        assert!(Role::Backfill.enabled(&toggles(false, 1, false)));
        assert!(Role::Backfill.enabled(&toggles(false, 4, false)));
        assert!(!Role::Backfill.enabled(&toggles(true, 0, true)));
    }
}
