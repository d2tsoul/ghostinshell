use gis_core::actions::{self, ArgKind};
use serde_json::{Map, Value};

/// Turns `key=value` words into the `args` object of a `request` for `action`,
/// typing each value by the kind of the action's arg of that name.
pub fn parse_args(action: &str, words: &[String]) -> Result<Map<String, Value>, String> {
    let spec = actions::find(action).ok_or_else(|| format!("no action {action}"))?;
    let mut args = Map::new();
    for word in words {
        let (key, value) = word
            .split_once('=')
            .ok_or_else(|| format!("{word}: expected key=value"))?;
        let arg = spec
            .args
            .iter()
            .find(|arg| arg.name == key)
            .ok_or_else(|| format!("{action} has no arg {key}"))?;
        let value = match arg.kind {
            ArgKind::Id => value
                .parse::<u64>()
                .map(Value::from)
                .map_err(|_| format!("{key}: expected an id, got {value:?}"))?,
            ArgKind::Text => Value::from(value),
        };
        if args.insert(key.to_owned(), value).is_some() {
            return Err(format!("{key} given twice"));
        }
    }
    Ok(args)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gis_core::actions::CATALOG;
    use serde_json::json;

    fn parse(action: &str, words: &[&str]) -> Result<Value, String> {
        let words: Vec<String> = words.iter().map(|word| word.to_string()).collect();
        parse_args(action, &words).map(Value::Object)
    }

    #[test]
    fn a_value_takes_the_kind_of_its_arg() {
        assert_eq!(
            parse("workspace.rename", &["title=2024"]),
            Ok(json!({"title": "2024"}))
        );
        assert_eq!(
            parse("workspace.rename", &["title=a=b"]),
            Ok(json!({"title": "a=b"}))
        );
        assert_eq!(parse("pane.focus", &["pane=7"]), Ok(json!({"pane": 7})));
        assert_eq!(parse("tab.new-terminal", &[]), Ok(json!({})));
    }

    #[test]
    fn a_bad_word_is_an_error_naming_its_arg() {
        for words in [
            &["pane=x"][..],
            &["pane"],
            &["pane=-1"],
            &["pane=1", "pane=2"],
        ] {
            let err = parse("pane.focus", words).unwrap_err();
            assert!(err.contains("pane"), "{words:?}: {err}");
        }
    }

    #[test]
    fn an_unknown_action_or_arg_is_named() {
        let err = parse("foo.bar", &[]).unwrap_err();
        assert!(err.contains("foo.bar"), "{err}");
        let err = parse("workspace.rename", &["colour=red"]).unwrap_err();
        assert!(err.contains("colour"), "{err}");
    }

    #[test]
    fn every_catalog_arg_parses_by_its_kind() {
        for action in CATALOG {
            for arg in action.args {
                let (word, expected) = match arg.kind {
                    ArgKind::Id => (format!("{}=7", arg.name), json!(7)),
                    ArgKind::Text => (format!("{}=7 x", arg.name), json!("7 x")),
                };
                assert_eq!(
                    parse_args(action.name, &[word]).map(Value::Object),
                    Ok(json!({ arg.name: expected })),
                    "{}",
                    action.name
                );
            }
        }
    }
}
