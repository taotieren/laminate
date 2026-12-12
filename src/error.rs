use thiserror::Error;

#[derive(Debug, Error)]
pub enum AgentWorkflowError {
    #[error("workflow backend error: {0}")]
    Backend(String),
}
