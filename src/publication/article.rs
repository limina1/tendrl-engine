//! NIP-23 article metadata the engine generates — pure.
//!
//! `published_at` is the unix time (stringified) of the **first** time an
//! article was published. `created_at` moves with every republish, so the
//! original has to be carried: an existing tag is never rewritten, and an
//! article that never had one gets it from the earliest version known.
//! `image` and `summary` are the author's (the composer's optional fields).

use serde_json::Value;

use crate::publication::event_util::event_tags;

/// NIP-23 long-form: the kind that carries `published_at`.
pub const KIND_ARTICLE: u32 = 30023;

fn valid(value: &str) -> Option<i64> {
    value.trim().parse::<i64>().ok().filter(|t| *t > 0)
}

/// The valid `published_at` in a tag list, if any.
pub fn published_at_of(tags: &[Vec<String>]) -> Option<i64> {
    tags.iter()
        .filter(|t| t.first().map(String::as_str) == Some("published_at"))
        .find_map(|t| t.get(1).and_then(|v| valid(v)))
}

/// When an article was first published, from every known version of its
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

/// Make an article's tags carry exactly one valid `published_at`: the one
/// it has, else `first`. Other kinds are left alone.
pub fn stamp_published_at(kind: u32, tags: &mut Vec<Vec<String>>, first: i64) {
    if kind != KIND_ARTICLE {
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
}
