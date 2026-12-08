use gis_core::actions::ActionSpec;
use serde_json::{Map, Value};

/// An action a view asks `RootView::run_action` to run, with its arguments.
#[derive(Debug, Clone, PartialEq)]
pub struct RunAction {
    pub action: &'static ActionSpec,
    pub args: Map<String, Value>,
}

impl RunAction {
    /// `action`, a catalog name, with one id argument `arg`.
    pub(crate) fn with_id(action: &str, arg: &str, id: u64) -> RunAction {
        let action = gis_core::actions::find(action)
            .unwrap_or_else(|| panic!("{action} is not in the catalog"));
        let mut args = Map::new();
        args.insert(arg.to_owned(), id.into());
        RunAction { action, args }
    }
}
