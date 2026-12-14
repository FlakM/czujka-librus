//! Backend selection for the summarisation calls.
//!
//! `AI_BACKEND=opencode` (default) runs the `opencode` CLI with DeepSeek;
//! `AI_BACKEND=openai` keeps the direct OpenAI chat-completions client.

use std::env;

use anyhow::Result;

use crate::models::{Analysis, AnnouncementItem, GradeItem, HomeworkItem, MessageItem};
use crate::openai::OpenAiClient;
use crate::opencode::OpenCodeClient;

pub enum AiClient {
    OpenAi(OpenAiClient),
    OpenCode(OpenCodeClient),
}

impl AiClient {
    pub fn from_env() -> Result<Self> {
        match env::var("AI_BACKEND")
            .unwrap_or_else(|_| "opencode".to_string())
            .trim()
            .to_lowercase()
            .as_str()
        {
            "openai" => Ok(Self::OpenAi(OpenAiClient::from_env()?)),
            "opencode" => Ok(Self::OpenCode(OpenCodeClient::from_env()?)),
            other => anyhow::bail!("unknown AI_BACKEND {:?} (expected opencode or openai)", other),
        }
    }

    pub fn description(&self) -> String {
        match self {
            Self::OpenAi(client) => client.description(),
            Self::OpenCode(client) => client.description(),
        }
    }

    pub async fn summarize_messages(&self, items: &[MessageItem]) -> Result<Analysis> {
        match self {
            Self::OpenAi(client) => client.summarize_messages(items).await,
            Self::OpenCode(client) => client.summarize_messages(items).await,
        }
    }

    pub async fn summarize_announcements(&self, items: &[AnnouncementItem]) -> Result<Analysis> {
        match self {
            Self::OpenAi(client) => client.summarize_announcements(items).await,
            Self::OpenCode(client) => client.summarize_announcements(items).await,
        }
    }

    pub async fn summarize_grades(&self, items: &[GradeItem]) -> Result<Analysis> {
        match self {
            Self::OpenAi(client) => client.summarize_grades(items).await,
            Self::OpenCode(client) => client.summarize_grades(items).await,
        }
    }

    pub async fn summarize_homework(&self, items: &[HomeworkItem]) -> Result<Analysis> {
        match self {
            Self::OpenAi(client) => client.summarize_homework(items).await,
            Self::OpenCode(client) => client.summarize_homework(items).await,
        }
    }
}
