pub mod capture;
pub mod error;
pub mod report;
pub mod runner;
pub mod variant;

pub use capture::SessionCapture;
pub use error::EvalError;
pub use report::{
    EvaluationReport, EvaluationRunResult, ReplayEvent, ScoreCard, ScoredEvaluationReport,
    ScoredRunResult, ToolResultRecord, UsageTotals,
};
pub use runner::{
    ExperimentExecutor, ExperimentRunner, LocalAgentExecutor, Scorer,
    build_replay_input,
};
pub use variant::{ExperimentVariant, ToolOverrideMode};

pub mod prelude {
    pub use crate::capture::SessionCapture;
    pub use crate::error::EvalError;
    pub use crate::report::{
        EvaluationReport, EvaluationRunResult, ReplayEvent, ScoreCard,
        ScoredEvaluationReport, ScoredRunResult, ToolResultRecord, UsageTotals,
    };
    pub use crate::runner::{
        ExperimentExecutor, ExperimentRunner, LocalAgentExecutor, Scorer,
        build_replay_input,
    };
    pub use crate::variant::{ExperimentVariant, ToolOverrideMode};
}