use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ManagedFileKind {
    ComputerUseGuidance,
    ComputerUseConfirmations,
    BrowserServiceJs,
    UnifiedCuaMcpJson,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PatchState {
    Pending { has_existing_patch: bool },
    Applied,
    Unrecognized,
}

#[derive(Debug, Clone)]
pub(super) struct ComputerUseVersionTarget {
    pub(super) scope: String,
    pub(super) version: String,
    pub(super) guidance_path: Option<PathBuf>,
    pub(super) confirmations_path: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub(super) struct BrowserServiceTarget {
    pub(super) scope: String,
    pub(super) version: String,
    pub(super) script_path: PathBuf,
}

#[derive(Debug, Clone)]
pub(super) struct UnifiedCuaMcpTarget {
    pub(super) scope: String,
    pub(super) version: String,
    pub(super) mcp_json_path: PathBuf,
    pub(super) target_browser_service_path: PathBuf,
}

#[derive(Debug, Default)]
pub(super) struct DiscoveredTargets {
    pub(super) computer_use: Vec<ComputerUseVersionTarget>,
    pub(super) browser_services: Vec<BrowserServiceTarget>,
    pub(super) unified_cua_mcps: Vec<UnifiedCuaMcpTarget>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct FileInspectSummary {
    pub(super) total_files: usize,
    pub(super) pending_count: usize,
    pub(super) applied_count: usize,
    pub(super) restorable_count: usize,
    pub(super) unrecognized_count: usize,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct DocsInspectSummary {
    pub(super) guidance: FileInspectSummary,
    pub(super) confirmations: FileInspectSummary,
    pub(super) browser_policy: FileInspectSummary,
}

impl DocsInspectSummary {
    pub(super) fn total_files(&self) -> usize {
        self.guidance.total_files + self.confirmations.total_files + self.browser_policy.total_files
    }

    pub(super) fn restorable_total(&self) -> usize {
        self.guidance.restorable_count
            + self.confirmations.restorable_count
            + self.browser_policy.restorable_count
    }

    pub(super) fn unrecognized_total(&self) -> usize {
        self.guidance.unrecognized_count
            + self.confirmations.unrecognized_count
            + self.browser_policy.unrecognized_count
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct ClearReport {
    pub(super) updated_guidance: usize,
    pub(super) updated_confirmations: usize,
    pub(super) updated_browser_policy: usize,
    pub(super) unrecognized_files: Vec<String>,
}

impl ClearReport {
    pub(super) fn updated_total(&self) -> usize {
        self.updated_guidance + self.updated_confirmations + self.updated_browser_policy
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct RestoreReport {
    pub(super) restored_guidance: usize,
    pub(super) restored_confirmations: usize,
    pub(super) restored_browser_policy: usize,
}

impl RestoreReport {
    pub(super) fn restored_total(&self) -> usize {
        self.restored_guidance + self.restored_confirmations + self.restored_browser_policy
    }
}

impl ManagedFileKind {
    pub(super) fn display_label(self) -> &'static str {
        match self {
            Self::ComputerUseGuidance => "guidance.md",
            Self::ComputerUseConfirmations => "confirmations.md",
            Self::BrowserServiceJs => "browser-service.mjs",
            Self::UnifiedCuaMcpJson => "unified-computer-use/.mcp.json",
        }
    }
}
