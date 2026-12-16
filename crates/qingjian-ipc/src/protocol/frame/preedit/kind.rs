//! preedit 片段种类（协议侧可序列化镜像）。

use serde::{Deserialize, Serialize};

use crate::MarkedKind;

/// preedit 片段的种类，DLL 按它选样式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PreeditKind {
    Typed,

    Rest,

    Corrected,

    AuxCode,
}

impl From<MarkedKind> for PreeditKind {
    fn from(kind: MarkedKind) -> Self {
        match kind {
            MarkedKind::Typed => Self::Typed,
            MarkedKind::Rest => Self::Rest,
            MarkedKind::Corrected => Self::Corrected,
            MarkedKind::AuxCode => Self::AuxCode,
        }
    }
}
