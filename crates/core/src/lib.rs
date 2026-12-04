#![cfg_attr(
    test,
    allow(
        clippy::disallowed_methods,
        reason = "a test runs processes directly; clippy.toml holds only production spawns to the recorded helpers"
    )
)]

pub mod arch_path_guard;
pub mod archive_name;
pub mod archive_selection;
pub mod artifact;
pub mod binary_artifact_guard;
pub mod binstall;
pub mod build_env;
pub mod build_plan;
pub mod cargo_lock;
pub mod cargo_package;
pub mod changelog_scope;
pub mod config;
pub mod content_source;
pub mod context;
pub mod crate_scope;
pub mod defaults_merge;
pub mod determinism;
pub mod determinism_report;
pub mod determinism_runner;
pub mod disk;
pub mod dist;
pub mod docker_build;
pub mod docker_detect;
pub mod download_url;
pub mod elf;
pub mod entry_gate;
pub mod env;
pub mod env_expand;
pub mod env_preflight;
pub mod env_source;
pub mod error_class;
pub mod extrafiles;
pub mod fs_atomic;
pub mod git;
pub mod gitea_url;
pub mod github_client;
pub mod github_host;
pub mod harness_signing;
pub mod hashing;
pub mod hooks;
pub mod http;
pub mod image_ref;
pub mod installer;
pub mod libc_check;
pub mod license;
pub mod log;
pub mod macho_check;
pub mod package_signature;
pub mod packagers;
pub mod parallel;
pub mod partial;
pub mod path_util;
pub mod pipe_skip;
pub mod preflight;
pub mod progress;
pub mod promote;
pub mod publish_evidence;
pub mod publish_report;
pub mod publisher;
pub mod publisher_kind;
pub mod redact;
pub mod release_tag;
pub mod retry;
pub mod run;
pub mod scm;
pub mod sde;
pub mod shell;
pub mod signature_assets;
pub mod signing;
pub mod stage;
pub mod stages;
pub mod step_summary;
pub mod target;
pub mod template;
pub mod template_file_render;
mod template_preprocess;
pub mod templated_files;
pub mod text;
pub mod tls;
pub mod tool_detect;
pub mod url;
pub mod user_command;
pub mod util;
pub mod verify_release_summary;
pub mod version;
pub mod version_files;

pub use determinism::DeterminismState;
pub use determinism_report::{
    AllowList, AllowListEntry, ArtifactRow, CURRENT_SCHEMA_VERSION, DeterminismReport, DriftRow,
};
pub use env_preflight::{
    EnvCheckFailure, EnvPreflightReport, EnvProbes, EnvRequirement, FailureKind, KeyKind,
    SourcedRequirement,
};
pub use env_source::{EnvSource, LayeredEnvSource, MapEnvSource, ProcessEnvSource};
pub use promote::{
    CANONICAL_TRACKS, DEFAULT_FROM_TRACK, PROMOTABLE_PUBLISHERS, Promotable, PromoteOutcome,
    PromoteReport, PromoteRequest, PromoteSelector, PromoteSkipReason, PromoteStatus,
    dispatch_promotions, is_promotion_capable,
};
pub use publish_evidence::{PublishEvidence, PublishEvidenceExtra};
pub use publish_report::{
    PublishReport, PublisherGroup, PublisherOutcome, PublisherResult, SkipReason,
};
pub use publisher::{
    AbsenceUnproven, CannotShowAbsent, LeftInPlaceByDesign, PreflightCheck, Publisher,
    ReconcileState, RollbackOutcome, failure_tally, rollback_empty_warning_msg,
    rollback_scope_label_available,
};
pub use publisher_kind::PublisherKind;
pub use verify_release_summary::VerifyReleaseSummary;

#[cfg(feature = "test-helpers")]
pub mod test_helpers;
