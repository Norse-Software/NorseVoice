use serde::{Deserialize, Serialize};

/// Who asks for something: the person in the app, or the agent over MCP.
///
/// The rule that the agent may pause and stop, but never start or resume, lives in
/// [`crate::Transport`] (D17.20, research 05 section 8). The same value is the author of an edit
/// step ([`crate::Step::by`]), written as `you` or `assistant`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Caller {
    #[serde(rename = "you")]
    User,
    #[serde(rename = "assistant")]
    Agent,
}

impl Caller {
    /// "Assistant" or "You", for lists and the history panel.
    pub fn label(self) -> &'static str {
        match self {
            Caller::User => "You",
            Caller::Agent => "Assistant",
        }
    }
}
