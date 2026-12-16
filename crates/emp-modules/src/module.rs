use serde::{Deserialize, Serialize};

/// An official module that Core knows how to install, update and host.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Module {
    Decision,
    Gateway,
    Aggregate,
    Team,
    Aero,
}

impl Module {
    pub const ALL: [Self; 5] = [
        Self::Decision,
        Self::Gateway,
        Self::Aggregate,
        Self::Team,
        Self::Aero,
    ];

    pub const fn id(self) -> &'static str {
        match self {
            Self::Decision => "decision",
            Self::Gateway => "gateway",
            Self::Aggregate => "aggregate",
            Self::Team => "team",
            Self::Aero => "aero",
        }
    }
}
