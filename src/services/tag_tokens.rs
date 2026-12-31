//! Tag tokens in recipe texts (`{Tag}`, `{!Tag}`, Foodly-FE #762): the FE renders them as tag
//! chips and matches the tag id exactly, so tokens are rewritten to the stored id spelling.

use std::collections::HashMap;

use crate::services::validation::normalize_tag;

/// Key a token or tag id is matched by: [`normalize_tag`], then lowercase, the same grouping as
/// `canonicalize_tags` (029).
#[must_use]
pub fn tag_token_key(raw: &str) -> String {
    normalize_tag(raw).to_lowercase()
}

/// Lookup for [`rewrite_tag_tokens`] from the existing tag ids: [`tag_token_key`] → id. A key that
/// several ids share is left out, so its tokens stay as they are.
#[must_use]
pub fn tag_token_lookup<I, S>(ids: I) -> HashMap<String, String>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let mut by_key: HashMap<String, Option<String>> = HashMap::new();
    for id in ids {
        let id = id.into();
        let key = tag_token_key(&id);
        if key.is_empty() {
            continue;
        }
        by_key
            .entry(key)
            .and_modify(|existing| *existing = None)
            .or_insert(Some(id));
    }
    by_key
        .into_iter()
        .filter_map(|(key, id)| id.map(|id| (key, id)))
        .collect()
}

/// Adds tag aliases (`old_id_lower` → `new_id`, Foodly-FE #764) to a [`tag_token_lookup`], so tokens
/// with an old id are rewritten to the tag it was renamed to. An alias wins over an id with the
/// same key, as on recipe saves (an alias key names a tag that no longer exists under it).
pub fn add_tag_aliases<I>(lookup: &mut HashMap<String, String>, aliases: I)
where
    I: IntoIterator<Item = (String, String)>,
{
    lookup.extend(aliases);
}

/// Rewrites every token `{X}` / `{!X}` (FE regex `\{(!?)([^{}]+)\}`) whose [`tag_token_key`] is in
/// `lookup` to `{id}` / `{!id}`; unknown tokens and all text outside tokens stay unchanged.
///
/// `lookup` maps keys to target ids, usually [`tag_token_lookup`]; a caller may add more keys
/// (e.g. old names after a rename).
#[must_use]
pub fn rewrite_tag_tokens(text: &str, lookup: &HashMap<String, String>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        let Some(end) = after.find(['{', '}']) else {
            out.push_str(&rest[open..]);
            return out;
        };
        // An empty body or a second `{` first: no token starts here, matching resumes after it.
        if end == 0 || after.as_bytes()[end] == b'{' {
            out.push('{');
            rest = after;
            continue;
        }
        let body = &after[..end];
        // `!?` is greedy but backtracks: `{!}` is the token `!` without negation.
        let (bang, name) = match body.strip_prefix('!') {
            Some(name) if !name.is_empty() => ("!", name),
            _ => ("", body),
        };
        match lookup.get(&tag_token_key(name)) {
            Some(id) => {
                out.push('{');
                out.push_str(bang);
                out.push_str(id);
                out.push('}');
            }
            None => out.push_str(&rest[open..=open + 1 + end]),
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lookup() -> HashMap<String, String> {
        tag_token_lookup(["Eigene kreation", "Wip", "BBQ & Grill", "Vegan"])
    }

    fn rewrite(text: &str) -> String {
        rewrite_tag_tokens(text, &lookup())
    }

    #[test]
    fn rewrites_to_the_stored_spelling() {
        assert_eq!(rewrite("{Eigene Kreation}"), "{Eigene kreation}");
        assert_eq!(rewrite("{!WIP}"), "{!Wip}");
        assert_eq!(rewrite("{eigene  kreation}"), "{Eigene kreation}");
        assert_eq!(rewrite("{ #bbq &   grill }"), "{BBQ & Grill}");
        assert_eq!(rewrite("{Vegan}"), "{Vegan}");
    }

    #[test]
    fn leaves_unknown_tokens_and_plain_text() {
        assert_eq!(rewrite("{Gibtsnicht}"), "{Gibtsnicht}");
        assert_eq!(rewrite("{!Gibtsnicht}"), "{!Gibtsnicht}");
        let plain = "200 g Mehl, ¼ TL Salz – gut verrühren.";
        assert_eq!(rewrite(plain), plain);
        assert_eq!(rewrite(""), "");
    }

    #[test]
    fn rewrites_several_tokens_in_one_text() {
        assert_eq!(
            rewrite("Erst {wip}, dann {!eigene kreation} und {vegan}; {Gibtsnicht} bleibt."),
            "Erst {Wip}, dann {!Eigene kreation} und {Vegan}; {Gibtsnicht} bleibt."
        );
    }

    #[test]
    fn braces_without_a_tag_stay() {
        for text in [
            "{}",
            "{ }",
            "{!}",
            "{{}}",
            "a { b",
            "a } b",
            "{!!}",
            "Menge {1/2} Tasse",
        ] {
            assert_eq!(rewrite(text), text, "{text:?}");
        }
    }

    #[test]
    fn matches_like_the_fe_regex_around_nested_braces() {
        // `{a{wip}` → only `{wip}` is a token; `{wip}}` → the first `}` closes it.
        assert_eq!(rewrite("{a{wip}"), "{a{Wip}");
        assert_eq!(rewrite("{wip}}"), "{Wip}}");
        assert_eq!(rewrite("{{wip}"), "{{Wip}");
        assert_eq!(rewrite("ä{wip}ö{"), "ä{Wip}ö{");
    }

    #[test]
    fn ambiguous_keys_stay_unchanged() {
        // Two ids with one key (possible without the lower(id) index, see 029).
        let lookup = tag_token_lookup(["Äpfel", "ÄPFEL", "Wip"]);
        assert_eq!(
            rewrite_tag_tokens("{äpfel} {wip}", &lookup),
            "{äpfel} {Wip}"
        );
    }

    #[test]
    fn aliases_map_old_ids_to_their_new_id() {
        let mut lookup = tag_token_lookup(["Portionen~svg:ab", "Eigene kreation", "Portionen"]);
        add_tag_aliases(
            &mut lookup,
            [
                ("portionen".to_string(), "Portionen~svg:ab".to_string()),
                ("a~b".to_string(), "A-b".to_string()),
            ],
        );
        assert_eq!(
            rewrite_tag_tokens(
                "{Portionen} {!portionen} {A~B} {eigene kreation} {x}",
                &lookup
            ),
            "{Portionen~svg:ab} {!Portionen~svg:ab} {A-b} {Eigene kreation} {x}"
        );
    }

    #[test]
    fn rewriting_twice_changes_nothing() {
        let once = rewrite("{eigene kreation} {!WIP} {x}");
        assert_eq!(rewrite(&once), once);
    }
}
