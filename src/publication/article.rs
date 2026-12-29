//! Metadata the engine generates for an addressable event — pure: its
//! identifier (`d`) and, for the kinds whose spec names it, `published_at`.
//!
//! Both are defaults the author may override by writing the tag themselves:
//! a `d` / `published_at` row in the author's own tags wins; none (or an
//! empty one) means the generated value.
//!
//! `published_at` is the unix time (stringified) of the **first** time an
//! article was published. `created_at` moves with every republish, so the
//! original has to be carried: an existing tag is never rewritten, and an
//! article that never had one gets it from the earliest version known.
//! `image` and `summary` are the author's (the composer's optional fields).

use serde_json::Value;

use crate::publication::compose::{ComposeState, TagEntry};
use crate::publication::event_util::event_tags;

/// NIP-23 long-form.
pub const KIND_ARTICLE: u32 = 30023;
/// NIP-54 wiki article.
pub const KIND_WIKI: u32 = 30818;

/// Kinds whose spec defines `published_at` as the first time the event was
/// published: articles (NIP-23), listings (NIP-99), bookmarks (NIP-B0),
/// addressable videos (NIP-71).
pub const PUBLISHED_AT_KINDS: &[u32] = &[KIND_ARTICLE, 30402, 30403, 39701, 34235, 34236];

pub fn carries_published_at(kind: u32) -> bool {
    PUBLISHED_AT_KINDS.contains(&kind)
}

/// An identifier as `kind` writes it: a wiki `d` is always normalized
/// (NIP-54, the same rule wikilinks resolve by); any other is kept.
pub fn clean_identifier(kind: u32, d: &str) -> String {
    match kind {
        KIND_WIKI => crate::nostrdown::normalize(d),
        _ => d.trim().to_string(),
    }
}

/// The identifier a title gives when the author sets none.
pub fn default_identifier(kind: u32, title: &str) -> String {
    match kind {
        KIND_WIKI => crate::nostrdown::normalize(title),
        _ => ComposeState::generate_d_tag(title),
    }
}

/// The `d` an atomic event is published under: the one given, else the
/// author's own `d` tag, else the title's.
pub fn atomic_identifier(kind: u32, title: &str, given: Option<&str>, tags: &[TagEntry]) -> String {
    given
        .into_iter()
        .chain(tags.iter().filter(|t| t.name == "d").map(|t| t.value.as_str()))
        .map(|d| clean_identifier(kind, d))
        .find(|d| !d.is_empty())
        .unwrap_or_else(|| default_identifier(kind, title))
}

/// Take the author's own `d` rows out of a tag list; the first non-empty
/// one is the identifier.
pub fn take_identifier(tags: &mut Vec<TagEntry>) -> Option<String> {
    let own = tags
        .iter()
        .filter(|t| t.name == "d")
        .map(|t| t.value.trim().to_string())
        .find(|d| !d.is_empty());
    tags.retain(|t| t.name != "d");
    own
}

/// The author's own `published_at`, checked: `Ok(None)` when there is none
/// (or it is empty), an error when it is not a unix time.
pub fn own_published_at(tags: &[Vec<String>]) -> Result<Option<i64>, String> {
    let written = tags
        .iter()
        .filter(|t| t.first().map(String::as_str) == Some("published_at"))
        .filter_map(|t| t.get(1))
        .find(|v| !v.trim().is_empty());
    match written {
        None => Ok(None),
        Some(v) => valid(v)
            .map(Some)
            .ok_or_else(|| format!("published_at must be a unix time in seconds, got `{v}`")),
    }
}

fn valid(value: &str) -> Option<i64> {
    value.trim().parse::<i64>().ok().filter(|t| *t > 0)
}

/// The valid `published_at` in a tag list, if any.
pub fn published_at_of(tags: &[Vec<String>]) -> Option<i64> {
    tags.iter()
        .filter(|t| t.first().map(String::as_str) == Some("published_at"))
        .find_map(|t| t.get(1).and_then(|v| valid(v)))
}

/// When an event was first published, from every known version of its
/// coordinate: the newest version that declares `published_at`, else the
/// earliest `created_at`. `None` = no version known (a first publish).
pub fn first_published(versions: &[Value]) -> Option<i64> {
    let created = |v: &Value| v.get("created_at").and_then(Value::as_i64);
    versions
        .iter()
        .filter_map(|v| Some((created(v)?, published_at_of(&event_tags(v))?)))
        .max_by_key(|(at, _)| *at)
        .map(|(_, published)| published)
        .or_else(|| versions.iter().filter_map(created).min())
}

/// Make an event's tags carry exactly one valid `published_at`: the one
/// it has, else `first`. Other kinds are left alone.
pub fn stamp_published_at(kind: u32, tags: &mut Vec<Vec<String>>, first: i64) {
    if !carries_published_at(kind) {
        return;
    }
    let at = published_at_of(tags).unwrap_or(first).to_string();
    let is = |t: &Vec<String>| t.first().map(String::as_str) == Some("published_at");
    match tags.iter().position(is) {
        Some(i) => {
            tags[i] = vec!["published_at".into(), at];
            let mut n = 0;
            tags.retain(|t| {
                n += is(t) as usize;
                !is(t) || n == 1
            });
        }
        None => tags.push(vec!["published_at".into(), at]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn row(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn the_declared_timestamp_wins_else_the_earliest_version() {
        assert_eq!(first_published(&[]), None);
        let bare = |at: i64| json!({"created_at": at, "tags": [["d", "x"]]});
        assert_eq!(first_published(&[bare(30), bare(10), bare(20)]), Some(10));
        let declared = json!({"created_at": 20, "tags": [["published_at", "5"]]});
        assert_eq!(first_published(&[bare(30), declared, bare(10)]), Some(5));
    }

    #[test]
    fn stamping_keeps_the_original_and_repairs_a_bad_value() {
        let mut tags = vec![row(&["d", "x"]), row(&["published_at", "5"]), row(&["published_at", "9"])];
        stamp_published_at(KIND_ARTICLE, &mut tags, 99);
        assert_eq!(tags, vec![row(&["d", "x"]), row(&["published_at", "5"])]);

        let mut tags = vec![row(&["published_at", "yesterday"])];
        stamp_published_at(KIND_ARTICLE, &mut tags, 99);
        assert_eq!(tags, vec![row(&["published_at", "99"])]);

        let mut wiki = vec![row(&["d", "x"])];
        stamp_published_at(30818, &mut wiki, 99);
        assert_eq!(wiki.len(), 1);
    }

    #[test]
    fn the_authors_identifier_wins_else_the_title_gives_one() {
        let own = |d: &str| vec![TagEntry::verbatim("d", vec![d.into()])];
        assert_eq!(atomic_identifier(KIND_ARTICLE, "My Post", None, &[]), "my-post");
        assert_eq!(atomic_identifier(KIND_ARTICLE, "My Post", None, &own("Kept As-Is")), "Kept As-Is");
        assert_eq!(atomic_identifier(KIND_ARTICLE, "My Post", None, &own(" ")), "my-post");
        assert_eq!(atomic_identifier(KIND_ARTICLE, "My Post", Some("x"), &own("y")), "x");
        // a wiki d is what [[Aesop's Fables]] resolves to
        assert_eq!(atomic_identifier(KIND_WIKI, "Aesop's Fables", None, &[]), "aesops-fables");
        assert_eq!(atomic_identifier(KIND_WIKI, "x", None, &own("What's Up?")), "whats-up");

        let mut tags = own("mine");
        tags.push(TagEntry::verbatim("t", vec!["a".into()]));
        assert_eq!(take_identifier(&mut tags).as_deref(), Some("mine"));
        assert_eq!(tags.len(), 1);
        assert_eq!(take_identifier(&mut tags), None);
    }

    #[test]
    fn a_written_published_at_must_be_a_unix_time() {
        assert_eq!(own_published_at(&[row(&["t", "x"])]), Ok(None));
        assert_eq!(own_published_at(&[row(&["published_at", ""])]), Ok(None));
        assert_eq!(own_published_at(&[row(&["published_at", "77"])]), Ok(Some(77)));
        assert!(own_published_at(&[row(&["published_at", "2026-01-01"])]).is_err());
    }
}
