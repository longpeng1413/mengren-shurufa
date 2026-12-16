//! preedit 组句拼音行单段。

use serde::{Deserialize, Serialize};

use crate::MarkedSegment;

use super::kind::PreeditKind;

/// preedit（组句拼音行）的一段。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreeditSegment {
    pub text: String,

    pub kind: PreeditKind,
}

impl From<&MarkedSegment> for PreeditSegment {
    fn from(segment: &MarkedSegment) -> Self {
        Self {
            text: segment.text.clone(),
            kind: segment.kind.into(),
        }
    }
}
