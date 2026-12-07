use serde::{Deserialize, Serialize};

pub const RATE: usize = 16_000;
pub const SEGMENT: usize = RATE * 20;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Start {
    pub version: u8,
    pub language: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Phrase {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unconfirmed: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub uncertain_words: Vec<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speaker_reason: Option<String>,
    pub start_ms: u64,
    pub end_ms: u64,
    pub speaker: String,
    pub text: String,
}

#[derive(Serialize, Deserialize)]
pub struct Identity {
    pub user: String,
    pub organization: String,
    pub retention: String,
}
