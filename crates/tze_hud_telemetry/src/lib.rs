//! # tze_hud_telemetry
//!
//! Structured telemetry for tze_hud. Per-frame timing, throughput,
//! and resource metrics emitted as machine-readable JSON.

pub mod collector;
pub mod idle_efficiency;
pub mod record;
#[cfg(any(test, feature = "dev-mode"))]
pub mod work_counts;

pub use collector::TelemetryCollector;
pub use idle_efficiency::{
    ConstrainedProfileIdentity, DORMANT_CONTENT_SCENARIO_NAME, DORMANT_CONTENT_SETTLING_MIN_MS,
    EfficiencyBudgetResult, EfficiencyGpuCounters, EfficiencyPacingIdentity, EfficiencyPacingMode,
    EfficiencyRendererIdentity, EfficiencyRuntimeIdentity, EfficiencyScenarioIdentity,
    EfficiencyViewport, EfficiencyWakeupCounters, EfficiencyWindowMode,
    QUIESCENT_EFFICIENCY_SCHEMA_VERSION, QUIESCENT_INTERVAL_MIN_MS,
    QUIESCENT_RUNTIME_WAKEUP_CEILING, QUIESCENT_SCENARIO_NAME, QUIESCENT_SCENARIO_VERSION,
    QUIESCENT_SETTLING_MIN_MS, QuiescentEfficiencyArtifact, QuiescentEfficiencyValidation,
    QuiescentMeasurementStatus,
};
pub use record::{
    DegradationDirection, DegradationEvent, DegradationRecoverySource, FrameTelemetry,
    LatencyBucket, SessionSummary,
};
#[cfg(any(test, feature = "dev-mode"))]
pub use work_counts::WorkCounts;
