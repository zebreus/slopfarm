use serde::{Deserialize, Serialize};
use serde_with::skip_serializing_none;

use crate::Extra;

/// The models an endpoint serves.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelList {
    #[serde(default = "list")]
    pub object: String,
    pub data: Vec<Model>,
    #[serde(flatten)]
    pub extra: Extra,
}

impl ModelList {
    pub fn new(data: Vec<Model>) -> Self {
        Self {
            object: list(),
            data,
            extra: Extra::new(),
        }
    }
}

/// A model that an endpoint serves.
#[skip_serializing_none]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Model {
    pub id: String,
    #[serde(default = "model")]
    pub object: String,
    /// Unix time in seconds when the model was created.
    pub created: Option<u64>,
    pub owned_by: Option<String>,
    /// When the model shuts down, as an ISO 8601 date.
    pub shutdown_date: Option<String>,
    #[serde(flatten)]
    pub extra: Extra,
}

impl Model {
    pub fn new(id: impl Into<String>, owned_by: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            object: model(),
            created: None,
            owned_by: Some(owned_by.into()),
            shutdown_date: None,
            extra: Extra::new(),
        }
    }
}

fn list() -> String {
    "list".into()
}

fn model() -> String {
    "model".into()
}
