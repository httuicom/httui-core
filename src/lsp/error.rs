use super::framing::FramingError;
use super::rpc::ResponseError;

#[derive(Debug, thiserror::Error)]
pub enum LspError {
    #[error("failed to start {program}: {source}")]
    Spawn {
        program: String,
        source: std::io::Error,
    },
    #[error("language server is not running")]
    NotRunning,
    #[error("language server exited before replying")]
    Exited,
    #[error("language server returned an error: {0}")]
    Rpc(ResponseError),
    #[error("invalid message from language server: {0}")]
    InvalidMessage(String),
    #[error("invalid JSON from language server: {0}")]
    InvalidJson(#[from] serde_json::Error),
    #[error("language server stream broke: {0}")]
    Framing(#[from] FramingError),
}
