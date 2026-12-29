//! Editing one section in place — pure planning, no IO.
//!
//! The reader opens a 30041 in the composer with its publication placed
//! around it; on publish the engine decides, from who signs what, how the
//! edit lands:
//!
//! - [`EditRoute::Republish`] — the editor signed the section: a new
//!   version under the **same `d`**. Every index that lists the coordinate
//!   picks it up; no index is touched.
//! - [`EditRoute::ForkIntoIndex`] — the section is someone else's but the
//!   containing index is the editor's: fork the section (minted `d`, `E` →
//!   the copied version, `p` → its author) and republish the editor's index
//!   with that one `a` swapped. No request — the editor owns the place.
//! - [`EditRoute::ForkAndRequest`] — neither is the editor's: fork the
//!   section and address a kind-818 merge request to its author
//!   (`merge_request::template`, target = the **section** coordinate,
//!   base = the edited version, source = the fork). Optionally a derivative
//!   index (`derivative_index`, one `a` swapped) so the editor's copy reads
//!   in context. Merging is the owner's `/merge-requests/:id/merge`: their
//!   own next version under their own `d`.
//!
//! The section's nostrdown reference tags (`w` / `ref` / `a` / `q` / `p`
//! from `nostrdown::reference_tags`) are recomputed: the ones the old
//! content produced are dropped, the new content's added. The format is
//! the edit's declared mimetype, else the base's own `m` (stamped either
//! way — a 30041 always carries `m`).

use serde::Serialize;
use serde_json::Value;

use crate::publication::article::{
    carries_published_at, clean_identifier, own_published_at, published_at_of, stamp_published_at,
};
use crate::publication::event_util::{coord_parts, event_coordinate, event_tags};
use crate::publication::merge_request::{derivative_index, fork_section, line_diff, DiffHunk};
use crate::signing::EventTemplate;

/// What the editor changed.
#[derive(Debug, Clone, Default)]
pub struct SectionEdit {
    pub content: String,
    /// New title; `None` keeps the base's.
    pub title: Option<String>,
    /// Declared mimetype (any alias `mimetype::canonical` knows); `None`
    /// keeps the base's `m`.
    pub format: Option<String>,
    /// The author's own tags (the composer's tags panel): when set, they
    /// replace the base's — engine-set and reference tags (`ENGINE_TAGS`)
    /// stay as the engine manages them. `None` keeps the base's tags.
    /// Two engine tags may be overridden by writing them here: an article's
    /// `published_at`, and the `d` of an own atomic event (a new address).
    pub tags: Option<Vec<Vec<String>>>,
    /// An article's first publication time, when the caller knows versions
    /// older than the base; `None` falls back to the base's `created_at`.
    /// Only read when the base declares no `published_at`.
    pub first_published: Option<i64>,
}

/// Tags the engine sets or derives (identity, placement, format, fork
/// lineage, and the reference tags recomputed from the content): an edit's
/// own `tags` never replace these.
pub const ENGINE_TAGS: &[&str] = &[
    "d", "title", "a", "e", "p", "m", "format", "client", "T", "N", "auto-update", "alt", "E", "A",
    "K", "P", "published_at", "w", "q", "ref",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EditRoute {
    Republish,
    /// An own atomic event under another `d`: a separate event; the edited
    /// one stays where it is.
    NewAddress,
    ForkIntoIndex,
    ForkAndRequest,
}

#[derive(Debug, Clone, Serialize)]
pub struct EditPlan {
    pub route: EditRoute,
    /// The edited event's kind (30041 / 30023 / 30818 / 30817 / 30040).
    pub kind: u32,
    /// Coordinate + id of the version that was edited.
    pub base_coordinate: String,
    pub base_id: String,
    /// The section's author (the owner a request goes to).
    pub owner: String,
    /// The new section: same `d` on `Republish`, a fork otherwise.
    pub section: EventTemplate,
    pub section_coordinate: String,
    /// `ForkIntoIndex`: the editor's index republished (same `d`).
    /// `ForkAndRequest` with a derivative asked for: the editor's copy.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub index: Option<EventTemplate>,
    /// Hunks base content → edited content.
    pub hunks: Vec<Vec<DiffHunk>>,
    pub title_changed: bool,
    /// The edited version's title (empty = it had none).
    pub title_before: String,
    pub format: String,
    /// The author's own tags the edit adds / removes (a changed value is one
    /// of each). Engine-set tags are never listed.
    pub tags_added: Vec<Vec<String>>,
    pub tags_removed: Vec<Vec<String>>,
    /// The edit changes nothing (content, title, format and tags all equal).
    pub unchanged: bool,
}

fn tag_name(t: &[String]) -> &str {
    t.first().map(String::as_str).unwrap_or("")
}

fn same_tag(a: &[String], b: &[String]) -> bool {
    a.first() == b.first() && a.get(1) == b.get(1)
}

/// The author's own rows of a tag list: engine tags out, trailing empty
/// values trimmed (`["-", ""]` = `["-"]`), each row once.
fn own_tags(tags: &[Vec<String>]) -> Vec<Vec<String>> {
    let mut out: Vec<Vec<String>> = Vec::new();
    for t in tags {
        let mut t = t.clone();
        while t.len() > 1 && t.last().is_some_and(String::is_empty) {
            t.pop();
        }
        if !tag_name(&t).is_empty() && !ENGINE_TAGS.contains(&tag_name(&t)) && !out.contains(&t) {
            out.push(t);
        }
    }
    out
}

/// `(added, removed)` own tags of an edit against the base, order aside.
fn tag_changes(base: &[Vec<String>], edit: &SectionEdit) -> (Vec<Vec<String>>, Vec<Vec<String>>) {
    let Some(new) = edit.tags.as_deref().map(own_tags) else {
        return Default::default();
    };
    let old = own_tags(base);
    let minus = |a: &[Vec<String>], b: &[Vec<String>]| -> Vec<Vec<String>> {
        a.iter().filter(|t| !b.contains(t)).cloned().collect()
    };
    (minus(&new, &old), minus(&old, &new))
}

/// Apply the edit to a section's tag list: title, `m`, and the reference
/// tags recomputed from old → new content. `client` is dropped (the signer
/// re-adds its own).
fn edited_tags(
    mut tags: Vec<Vec<String>>,
    old_content: &str,
    edit: &SectionEdit,
    format: Option<&str>,
) -> Vec<Vec<String>> {
    tags.retain(|t| tag_name(t) != "client");
    if let Some(own) = &edit.tags {
        tags.retain(|t| ENGINE_TAGS.contains(&tag_name(t)));
        tags.extend(own_tags(own));
    }
    // reference tags the old content produced → out; the new content's → in
    let old_refs = crate::nostrdown::reference_tags(old_content);
    let new_refs = crate::nostrdown::reference_tags(&edit.content);
    tags.retain(|t| {
        !old_refs.iter().any(|o| same_tag(o, t)) || new_refs.iter().any(|n| same_tag(n, t))
    });
    for n in new_refs {
        if !tags.iter().any(|t| same_tag(t, &n)) {
            tags.push(n);
        }
    }
    if let Some(title) = edit
        .title
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
    {
        match tags.iter_mut().find(|t| tag_name(t) == "title") {
            Some(t) if t.len() >= 2 => t[1] = title.to_string(),
            Some(t) => t.push(title.to_string()),
            None => tags.push(vec!["title".into(), title.to_string()]),
        }
    }
    if let Some(format) = format {
        tags.retain(|t| tag_name(t) != "m" && tag_name(t) != "format");
        tags.push(vec!["m".into(), format.to_string()]);
    }
    tags
}

/// Put the author's own `published_at` in place of whatever is declared.
fn set_published_at(tags: &mut Vec<Vec<String>>, own: Option<i64>) {
    if let Some(at) = own {
        tags.retain(|t| tag_name(t) != "published_at");
        tags.push(vec!["published_at".into(), at.to_string()]);
    }
}

/// Kinds this module edits: the publication section, the atomic long-form /
/// wiki kinds, and a publication index's own title and tags (own only — its
/// `a` list is never touched here).
pub const EDITABLE_KINDS: [u32; 5] = [30041, 30023, 30818, 30817, 30040];

/// Keep the derived twins in step after an edit: `T` (title slug) follows
/// `title`, `N` (author slugs) follows `author`. Only on events that carry a
/// `T`, and only where the old value was the derived one.
fn refresh_derived_tags(before: &[Vec<String>], tags: &mut Vec<Vec<String>>) {
    use crate::publication::compose::ComposeState;
    let title = |ts: &[Vec<String>]| {
        ts.iter()
            .find(|t| tag_name(t) == "title")
            .and_then(|t| t.get(1).cloned())
            .unwrap_or_default()
    };
    let Some(at) = tags.iter().position(|t| tag_name(t) == "T") else {
        return;
    };
    let old_slug = ComposeState::generate_d_tag(&title(before));
    let new_slug = ComposeState::generate_d_tag(&title(tags));
    if old_slug != new_slug && tags[at].get(1) == Some(&old_slug) {
        tags[at][1] = new_slug;
    }
    let old_n: Vec<Vec<String>> = before.iter().filter(|t| tag_name(t) == "N").cloned().collect();
    let new_n = ComposeState::author_n_tags(tags);
    if old_n != new_n && old_n == ComposeState::author_n_tags(before) {
        tags.retain(|t| tag_name(t) != "N");
        tags.extend(new_n);
    }
}

/// The copy process for an atomic article (NIP-54 § Forks): every tag
/// verbatim under the **same `d`** in the editor's name, earlier fork
/// markers dropped, `a` + `e` to the copied version with the `fork`
/// marker, `p` to its author.
pub fn fork_atomic(
    base: &Value,
    base_coord: &str,
    editor: &str,
    relay_hint: &str,
    now: i64,
) -> Result<EventTemplate, String> {
    let kind = base.get("kind").and_then(Value::as_u64).ok_or("no kind")? as u32;
    let author = base.get("pubkey").and_then(Value::as_str).ok_or("no pubkey")?;
    let id = base.get("id").and_then(Value::as_str).ok_or("no id")?;
    let mut tags: Vec<Vec<String>> = event_tags(base)
        .into_iter()
        .filter(|t| tag_name(t) != "client" && t.get(3).map(String::as_str) != Some("fork"))
        .collect();
    tags.push(vec!["a".into(), base_coord.to_string(), relay_hint.to_string(), "fork".into()]);
    tags.push(vec!["e".into(), id.to_string(), relay_hint.to_string(), "fork".into()]);
    if !tags
        .iter()
        .any(|t| tag_name(t) == "p" && t.get(1).map(String::as_str) == Some(author))
    {
        tags.push(vec!["p".into(), author.to_string()]);
    }
    Ok(EventTemplate {
        kind,
        created_at: now,
        tags,
        content: String::new(),
        pubkey: Some(editor.to_string()),
    })
}

fn title_of(ev: &Value) -> String {
    event_tags(ev)
        .into_iter()
        .find(|t| tag_name(t) == "title")
        .and_then(|t| t.get(1).cloned())
        .unwrap_or_default()
}

/// Plan an edit of `base` (a 30041) by `editor`. `index` is the containing
/// 30040 the reader opened it from, when there is one; `with_derivative`
/// asks for the editor's copy of that index on the request route.
pub fn plan(
    base: &Value,
    index: Option<&Value>,
    editor: &str,
    edit: &SectionEdit,
    relay_hint: &str,
    with_derivative: bool,
    now: i64,
) -> Result<EditPlan, String> {
    let kind = base.get("kind").and_then(Value::as_u64).unwrap_or(0) as u32;
    if !EDITABLE_KINDS.contains(&kind) {
        return Err(format!("kind {kind} cannot be edited here (30041, 30023, 30818, 30817, 30040)"));
    }
    if editor.len() != 64 {
        return Err("editor must be a 64-hex pubkey".into());
    }
    let base_coord = event_coordinate(base).ok_or("the section has no d tag")?;
    let base_id = base
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let owner = base
        .get("pubkey")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    // An index has no text of its own: no format, and no fork route.
    let is_index = kind == 30040;
    if is_index && owner != editor {
        return Err("only its author can change a publication's title and tags".into());
    }
    let own_m = crate::mimetype::from_event(base);
    let format = match edit.format.as_deref() {
        _ if is_index => "",
        Some(f) => crate::mimetype::canonical(f).ok_or_else(|| format!("unknown format `{f}`"))?,
        None => own_m
            .or_else(|| crate::mimetype::for_kind(kind as u64))
            .ok_or("the event declares no format — pick one (markdown, org, asciidoc, plain)")?,
    }
    .to_string();
    // `m` is stamped on every 30041; on a kind whose format the spec fixes
    // it is written only when declared (the base had one, or the edit
    // differs from the kind's format).
    let stamp = !is_index
        && (kind == 30041
            || own_m.is_some()
            || crate::mimetype::for_kind(kind as u64) != Some(format.as_str()));
    let stamp_fmt = stamp.then_some(format.as_str());
    let old_content = base.get("content").and_then(Value::as_str).unwrap_or("");
    let old_title = title_of(base);
    let title_changed = edit
        .title
        .as_deref()
        .map(str::trim)
        .is_some_and(|t| !t.is_empty() && t != old_title);
    let format_changed = !is_index && own_m.or_else(|| crate::mimetype::for_kind(kind as u64)) != Some(format.as_str());
    let (mut tags_added, mut tags_removed) = tag_changes(&event_tags(base), edit);
    // The two generated tags the author may set: only a value that differs
    // from the base's is a change.
    let own_rows = edit.tags.as_deref().unwrap_or(&[]);
    let own_date = if carries_published_at(kind) { own_published_at(own_rows)? } else { None };
    let base_date = published_at_of(&event_tags(base));
    if own_date.is_some() && own_date != base_date {
        let row = |at: i64| vec!["published_at".to_string(), at.to_string()];
        tags_added.extend(own_date.map(row));
        tags_removed.extend(base_date.map(row));
    }
    let base_d = coord_parts(&base_coord).map(|(_, _, d)| d.to_string()).unwrap_or_default();
    let new_d = own_rows
        .iter()
        .filter(|t| tag_name(t) == "d")
        .filter_map(|t| t.get(1))
        .map(|d| clean_identifier(kind, d))
        .find(|d| !d.is_empty())
        .filter(|d| *d != base_d)
        // Anywhere else a `d` row is ignored, like any engine tag: a fork's
        // is the engine's, and publications point at a section's.
        .filter(|_| owner == editor && kind != 30041 && !is_index);
    if let Some(d) = &new_d {
        tags_added.push(vec!["d".into(), d.clone()]);
        tags_removed.push(vec!["d".into(), base_d.clone()]);
    }
    let unchanged = old_content == edit.content
        && !title_changed
        && !format_changed
        && tags_added.is_empty()
        && tags_removed.is_empty();
    let first_published = edit
        .first_published
        .or_else(|| base.get("created_at").and_then(Value::as_i64))
        .unwrap_or(now);
    let hunks = line_diff(old_content, &edit.content);

    // A replacement must be newer than what it replaces, even when several
    // edits of one publication are signed within the same second.
    let after = |ev: &Value| {
        let at = ev.get("created_at").and_then(Value::as_i64).unwrap_or(0);
        now.max(at + 1)
    };
    let index = index.filter(|ix| {
        kind == 30041
            && ix.get("kind").and_then(Value::as_u64) == Some(30040)
            && event_tags(ix).iter().any(|t| {
                tag_name(t) == "a" && t.get(1).map(String::as_str) == Some(base_coord.as_str())
            })
    });

    if owner == editor {
        let mut tags = edited_tags(event_tags(base), old_content, edit, stamp_fmt);
        refresh_derived_tags(&event_tags(base), &mut tags);
        set_published_at(&mut tags, own_date);
        stamp_published_at(kind, &mut tags, first_published);
        let (route, section_coordinate) = match &new_d {
            Some(d) => {
                if let Some(t) = tags.iter_mut().find(|t| tag_name(t) == "d") {
                    *t = vec!["d".into(), d.clone()];
                }
                (EditRoute::NewAddress, format!("{kind}:{editor}:{d}"))
            }
            None => (EditRoute::Republish, base_coord.clone()),
        };
        return Ok(EditPlan {
            route,
            kind,
            base_coordinate: base_coord.clone(),
            base_id,
            owner,
            section: EventTemplate {
                kind,
                created_at: after(base),
                tags,
                content: edit.content.clone(),
                pubkey: Some(editor.to_string()),
            },
            section_coordinate,
            index: None,
            hunks,
            title_changed,
            title_before: old_title.clone(),
            format,
            tags_added,
            tags_removed,
            unchanged,
        });
    }

    let mut fork = if kind == 30041 {
        fork_section(base, editor, relay_hint, now)?
    } else {
        fork_atomic(base, &base_coord, editor, relay_hint, now)?
    };
    fork.tags = edited_tags(fork.tags, old_content, edit, stamp_fmt);
    refresh_derived_tags(&event_tags(base), &mut fork.tags);
    set_published_at(&mut fork.tags, own_date);
    stamp_published_at(kind, &mut fork.tags, first_published);
    fork.content = edit.content.clone();
    let fork_d = fork
        .tags
        .iter()
        .find(|t| tag_name(t) == "d")
        .and_then(|t| t.get(1).cloned())
        .ok_or("fork has no d")?;
    let fork_coord = format!("{kind}:{editor}:{fork_d}");

    let index_owner = index.and_then(|ix| ix.get("pubkey").and_then(Value::as_str));
    if let (Some(ix), Some(ix_owner)) = (index, index_owner) {
        if ix_owner == editor {
            // The editor's own index: swap the one `a`, keep its `d`.
            let mut tags: Vec<Vec<String>> = event_tags(ix)
                .into_iter()
                .filter(|t| tag_name(t) != "client")
                .collect();
            for t in tags.iter_mut() {
                if tag_name(t) == "a" && t.get(1).map(String::as_str) == Some(base_coord.as_str()) {
                    t[1] = fork_coord.clone();
                    if t.len() >= 3 {
                        t[2] = relay_hint.to_string();
                    }
                }
            }
            return Ok(EditPlan {
                route: EditRoute::ForkIntoIndex,
                kind,
                base_coordinate: base_coord,
                base_id,
                owner,
                section: fork,
                section_coordinate: fork_coord,
                index: Some(EventTemplate {
                    kind: 30040,
                    created_at: after(ix),
                    tags,
                    content: ix
                        .get("content")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    pubkey: Some(editor.to_string()),
                }),
                hunks,
                title_changed,
                title_before: old_title.clone(),
                format,
                tags_added,
                tags_removed,
                unchanged,
            });
        }
    }

    let derivative = match index.filter(|_| with_derivative) {
        Some(ix) => Some(
            derivative_index(
                ix,
                &[(base_coord.clone(), fork_coord.clone())],
                None,
                editor,
                relay_hint,
                now,
            )?
            .0,
        ),
        None => None,
    };
    Ok(EditPlan {
        route: EditRoute::ForkAndRequest,
        kind,
        base_coordinate: base_coord,
        base_id,
        owner,
        section: fork,
        section_coordinate: fork_coord,
        index: derivative,
        hunks,
        title_changed,
        title_before: old_title.clone(),
        format,
        tags_added,
        tags_removed,
        unchanged,
    })
}

/// The 818 for a `ForkAndRequest` plan once the fork is signed.
pub fn merge_request_for(
    plan: &EditPlan,
    fork_id: &str,
    message: &str,
    hints: &crate::publication::merge_request::MergeHints,
    now: i64,
) -> Result<EventTemplate, String> {
    let (_, owner, _) = coord_parts(&plan.base_coordinate).ok_or("bad base coordinate")?;
    let content = if message.trim().is_empty() {
        default_message(plan)
    } else {
        message.trim().to_string()
    };
    crate::publication::merge_request::template(
        &plan.base_coordinate,
        Some(&plan.base_id),
        Some(fork_id),
        owner,
        &content,
        hints,
        now,
    )
}

/// "Edit to “<title>”: +3 −1 lines" — the 818's content when the editor
/// leaves the message empty.
pub fn default_message(plan: &EditPlan) -> String {
    let (mut add, mut del) = (0usize, 0usize);
    for h in plan.hunks.iter().flatten() {
        match h.kind {
            crate::publication::merge_request::DiffKind::Added => add += 1,
            crate::publication::merge_request::DiffKind::Removed => del += 1,
            _ => {}
        }
    }
    let title = plan
        .section
        .tags
        .iter()
        .find(|t| tag_name(t) == "title")
        .and_then(|t| t.get(1))
        .cloned()
        .unwrap_or_default();
    let mut names: Vec<&str> = Vec::new();
    for t in plan.tags_added.iter().chain(&plan.tags_removed) {
        if !names.contains(&tag_name(t)) {
            names.push(tag_name(t));
        }
    }
    if add + del == 0 && !names.is_empty() {
        let what = if title.is_empty() { "a section".into() } else { format!("“{title}”") };
        return format!("Edit to {what}: tags {}", names.join(", "));
    }
    if title.is_empty() {
        format!("Edit to a section: +{add} −{del} lines")
    } else {
        format!("Edit to “{title}”: +{add} −{del} lines")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const ALICE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const BOB: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const SEC_ID: &str = "1111111111111111111111111111111111111111111111111111111111111111";
    const IX_ID: &str = "2222222222222222222222222222222222222222222222222222222222222222";

    fn section(author: &str, content: &str) -> Value {
        json!({
            "id": SEC_ID, "kind": 30041, "pubkey": author, "created_at": 10,
            "content": content,
            "tags": [["d", "s1"], ["title", "One"], ["m", "text/markdown"], ["w", "old-topic"], ["t", "keep"], ["client", "x"]]
        })
    }

    fn index(author: &str, section_author: &str) -> Value {
        json!({
            "id": IX_ID, "kind": 30040, "pubkey": author, "created_at": 10, "content": "",
            "tags": [["d", "book"], ["title", "Book"], ["a", format!("30041:{section_author}:s0")], ["a", format!("30041:{section_author}:s1"), "wss://r"], ["a", format!("30041:{section_author}:s2")]]
        })
    }

    fn edit(content: &str) -> SectionEdit {
        SectionEdit {
            content: content.into(),
            ..Default::default()
        }
    }

    fn tag<'a>(t: &'a EventTemplate, name: &str) -> Vec<&'a Vec<String>> {
        t.tags.iter().filter(|r| r[0] == name).collect()
    }

    #[test]
    fn own_section_republishes_under_the_same_d_and_recomputes_ref_tags() {
        let base = section(ALICE, "see [[old topic]]");
        let p = plan(
            &base,
            Some(&index(ALICE, ALICE)),
            ALICE,
            &edit("see [[new topic]] now"),
            "",
            false,
            99,
        )
        .unwrap();
        assert_eq!(p.route, EditRoute::Republish);
        assert_eq!(p.section_coordinate, format!("30041:{ALICE}:s1"));
        assert_eq!(tag(&p.section, "d")[0][1], "s1");
        assert!(p.index.is_none(), "the index lists the coordinate already");
        let w: Vec<&str> = tag(&p.section, "w").iter().map(|t| t[1].as_str()).collect();
        assert_eq!(w, vec!["new-topic"], "old ref tag out, new in");
        assert_eq!(tag(&p.section, "t")[0][1], "keep", "hand tags kept");
        assert!(tag(&p.section, "client").is_empty());
        assert_eq!(tag(&p.section, "m")[0][1], "text/markdown");
        assert!(tag(&p.section, "E").is_empty());
        assert!(!p.unchanged);
    }

    #[test]
    fn foreign_section_in_my_index_forks_and_swaps_the_one_a() {
        let base = section(ALICE, "text");
        let ix = index(BOB, ALICE);
        let p = plan(
            &base,
            Some(&ix),
            BOB,
            &edit("better text"),
            "wss://mine",
            false,
            99,
        )
        .unwrap();
        assert_eq!(p.route, EditRoute::ForkIntoIndex);
        assert!(p.section_coordinate.starts_with(&format!("30041:{BOB}:")));
        let e = tag(&p.section, "E");
        assert_eq!(e[0][1], SEC_ID);
        assert_eq!(tag(&p.section, "p")[0][1], ALICE);
        let ixt = p.index.as_ref().unwrap();
        assert_eq!(tag(ixt, "d")[0][1], "book", "my index keeps its d");
        let a: Vec<&str> = tag(ixt, "a").iter().map(|t| t[1].as_str()).collect();
        assert_eq!(a[1], p.section_coordinate, "swapped in place");
        assert_eq!(a[0], format!("30041:{ALICE}:s0"));
        assert_eq!(tag(ixt, "a")[1][2], "wss://mine");
    }

    #[test]
    fn foreign_section_in_a_foreign_index_forks_and_requests() {
        let base = section(ALICE, "text");
        let ix = index(ALICE, ALICE);
        let p = plan(
            &base,
            Some(&ix),
            BOB,
            &SectionEdit {
                content: "text".into(),
                title: Some("Uno".into()),
                format: None,
                tags: None,
                ..Default::default()
            },
            "",
            false,
            99,
        )
        .unwrap();
        assert_eq!(p.route, EditRoute::ForkAndRequest);
        assert!(p.index.is_none());
        assert!(p.title_changed && !p.unchanged);
        assert_eq!(tag(&p.section, "title")[0][1], "Uno");
        let mr = merge_request_for(
            &p,
            SEC_ID.replace('1', "3").as_str(),
            "",
            &Default::default(),
            100,
        )
        .unwrap();
        assert_eq!(mr.kind, 818);
        assert_eq!(
            mr.tags[0],
            vec!["a".to_string(), format!("30041:{ALICE}:s1")]
        );
        assert_eq!(mr.tags[1], vec!["e".to_string(), SEC_ID.to_string()]);
        assert_eq!(mr.tags[2][3], "source");
        assert_eq!(mr.tags[3], vec!["p".to_string(), ALICE.to_string()]);
        assert!(mr.content.contains("Uno"));
        // with a derivative: the editor's copy of the index, one a swapped
        let p2 = plan(&base, Some(&ix), BOB, &edit("x"), "", true, 99).unwrap();
        let d = p2.index.unwrap();
        assert_ne!(tag(&d, "d")[0][1], "book");
        assert!(tag(&d, "a").iter().any(|t| t[1] == p2.section_coordinate));
    }

    #[test]
    fn a_foreign_wiki_forks_under_the_same_d_with_nip54_markers() {
        let wiki = json!({
            "id": SEC_ID, "kind": 30818, "pubkey": ALICE, "created_at": 10,
            "content": "= Bitcoin\n\nA coin.",
            "tags": [["d", "bitcoin"], ["title", "Bitcoin"], ["client", "x"]]
        });
        let p = plan(&wiki, Some(&index(BOB, ALICE)), BOB, &edit("= Bitcoin\n\nA better coin."), "wss://h", false, 5).unwrap();
        assert_eq!(p.route, EditRoute::ForkAndRequest, "an index never applies to an atomic kind");
        assert_eq!(p.kind, 30818);
        assert_eq!(p.section.kind, 30818);
        assert_eq!(p.section_coordinate, format!("30818:{BOB}:bitcoin"), "same d, my key");
        assert!(tag(&p.section, "m").is_empty(), "30818 is AsciiDoc by spec — no m stamped");
        let a = tag(&p.section, "a");
        assert_eq!(a[0][1], format!("30818:{ALICE}:bitcoin"));
        assert_eq!(a[0][3], "fork");
        assert_eq!(tag(&p.section, "e")[0][1], SEC_ID);
        assert!(p.index.is_none());
        let mr = merge_request_for(&p, &"3".repeat(64), "", &Default::default(), 6).unwrap();
        assert_eq!(mr.tags[0][1], format!("30818:{ALICE}:bitcoin"));
        // own 30023 republishes, same d
        let mut post = wiki.clone();
        post["kind"] = json!(30023);
        let own = plan(&post, None, ALICE, &edit("new body"), "", false, 5).unwrap();
        assert_eq!(own.route, EditRoute::Republish);
        assert_eq!(own.section.kind, 30023);
        assert_eq!(own.format, "text/markdown");
        assert!(tag(&own.section, "m").is_empty());
        // a kind outside the set is refused
        post["kind"] = json!(1);
        assert!(plan(&post, None, ALICE, &edit("x"), "", false, 5).is_err());
    }

    #[test]
    fn an_index_that_does_not_list_the_section_is_ignored_and_format_is_stamped() {
        let mut base = section(ALICE, "x");
        base["tags"] = json!([["d", "s9"], ["title", "Nine"]]);
        assert!(
            plan(&base, None, ALICE, &edit("y"), "", false, 1).is_err(),
            "no m and no declared format"
        );
        let p = plan(
            &base,
            Some(&index(BOB, ALICE)),
            BOB,
            &SectionEdit {
                content: "y".into(),
                title: None,
                format: Some("org".into()),
                tags: Some(vec![vec!["t".into(), "fungi".into()], vec!["d".into(), "nope".into()]]),
                ..Default::default()
            },
            "",
            false,
            1,
        )
        .unwrap();
        assert_eq!(
            p.route,
            EditRoute::ForkAndRequest,
            "s9 is not in the index → not my place to swap"
        );
        assert_eq!(tag(&p.section, "m")[0][1], "text/org");
        // the author's tags come in; an engine tag in them (`d`) does not
        assert_eq!(tag(&p.section, "t"), vec![&vec!["t".to_string(), "fungi".into()]]);
        assert_eq!(tag(&p.section, "d").len(), 1);
        assert_ne!(tag(&p.section, "d")[0][1], "nope");
        let same = plan(&section(ALICE, "x"), None, ALICE, &edit("x"), "", false, 1).unwrap();
        assert!(same.unchanged);
    }

    fn article(extra: Value) -> Value {
        let mut tags = vec![json!(["d", "post"]), json!(["title", "Post"])];
        tags.extend(extra.as_array().unwrap().iter().cloned());
        json!({"id": SEC_ID, "kind": 30023, "pubkey": ALICE, "created_at": 10, "content": "body", "tags": tags})
    }

    fn tag_edit(tags: &[&[&str]]) -> SectionEdit {
        SectionEdit {
            content: "body".into(),
            tags: Some(tags.iter().map(|t| t.iter().map(|v| v.to_string()).collect()).collect()),
            ..Default::default()
        }
    }

    #[test]
    fn a_tag_only_edit_is_a_change() {
        let base = article(json!([["summary", "a, b"], ["t", "x"], ["client", "c"]]));
        let same = plan(&base, None, ALICE, &tag_edit(&[&["t", "x"], &["summary", "a, b"]]), "", false, 99).unwrap();
        assert!(same.unchanged, "order aside, the same tags");
        let p = plan(&base, None, ALICE, &tag_edit(&[&["summary", "new, one"], &["t", "x"]]), "", false, 99).unwrap();
        assert!(!p.unchanged);
        assert!(p.hunks.is_empty());
        assert_eq!(p.tags_added, vec![vec!["summary".to_string(), "new, one".into()]]);
        assert_eq!(p.tags_removed, vec![vec!["summary".to_string(), "a, b".into()]]);
        assert_eq!(tag(&p.section, "summary"), vec![&vec!["summary".to_string(), "new, one".into()]]);
        assert_eq!(default_message(&p), "Edit to “Post”: tags summary");
        let cleared = plan(&base, None, ALICE, &tag_edit(&[&["t", "x"]]), "", false, 99).unwrap();
        assert!(!cleared.unchanged && tag(&cleared.section, "summary").is_empty());
    }

    #[test]
    fn an_article_keeps_its_original_published_at() {
        let at = |base: &Value, e: &SectionEdit| {
            let p = plan(base, None, ALICE, e, "", false, 99).unwrap();
            assert_eq!(p.section.created_at, 99);
            let t = tag(&p.section, "published_at");
            assert_eq!(t.len(), 1);
            t[0][1].clone()
        };
        let dated = article(json!([["published_at", "5"]]));
        let mut e = tag_edit(&[&["t", "x"]]);
        e.first_published = Some(3);
        assert_eq!(at(&dated, &e), "5");
        let bare = article(json!([]));
        assert_eq!(at(&bare, &e), "3", "the earliest version known");
        e.first_published = None;
        assert_eq!(at(&bare, &e), "10", "else the edited version's own time");
        // a missing tag alone is not an edit
        assert!(plan(&bare, None, ALICE, &tag_edit(&[]), "", false, 99).unwrap().unchanged);
    }

    #[test]
    fn the_author_may_set_published_at() {
        let go = |base: &Value, e: &SectionEdit| plan(base, None, ALICE, e, "", false, 99);
        let row = |v: &str| vec!["published_at".to_string(), v.to_string()];
        let dated = article(json!([["published_at", "5"]]));
        let p = go(&dated, &tag_edit(&[&["published_at", "3"]])).unwrap();
        assert!(!p.unchanged, "a new date alone republishes");
        assert_eq!((p.tags_added, p.tags_removed), (vec![row("3")], vec![row("5")]));
        assert_eq!(tag(&p.section, "published_at"), vec![&row("3")]);
        assert!(go(&dated, &tag_edit(&[&["published_at", "5"]])).unwrap().unchanged);
        // anchoring an article that never declared one is a change
        let bare = article(json!([]));
        let p = go(&bare, &tag_edit(&[&["published_at", "10"]])).unwrap();
        assert!(!p.unchanged && p.tags_removed.is_empty());
        assert!(go(&bare, &tag_edit(&[&["published_at", ""]])).unwrap().unchanged);
        assert!(go(&bare, &tag_edit(&[&["published_at", "soon"]])).is_err());
    }

    #[test]
    fn another_d_is_a_separate_event_and_own_atomic_only() {
        let base = article(json!([["published_at", "5"]]));
        let e = tag_edit(&[&["d", "moved"]]);
        let p = plan(&base, None, ALICE, &e, "", false, 99).unwrap();
        assert_eq!(p.route, EditRoute::NewAddress);
        assert_eq!(p.section_coordinate, format!("30023:{ALICE}:moved"));
        assert_eq!(tag(&p.section, "d"), vec![&vec!["d".to_string(), "moved".into()]]);
        assert_eq!(tag(&p.section, "published_at")[0][1], "5");
        assert!(!p.unchanged);
        let same_d = event_tags(&base)[0][1].clone();
        assert!(plan(&base, None, ALICE, &tag_edit(&[&["d", &same_d]]), "", false, 99).unwrap().unchanged);
        // a fork or a section ignores it, like any engine tag
        let fork = plan(&base, None, BOB, &e, "", false, 99).unwrap();
        assert_eq!((fork.route, tag(&fork.section, "d")[0][1].as_str()), (EditRoute::ForkAndRequest, same_d.as_str()));
        let own = plan(&section(ALICE, "body"), None, ALICE, &e, "", false, 99).unwrap();
        assert_eq!((own.route, tag(&own.section, "d")[0][1].as_str()), (EditRoute::Republish, "s1"));
    }

    #[test]
    fn an_own_index_republishes_its_title_and_tags_alone() {
        let mut ix = index(ALICE, ALICE);
        ix["tags"].as_array_mut().unwrap().extend([json!(["T", "book"]), json!(["author", "Ann"]), json!(["N", "ann"])]);
        let e = SectionEdit {
            title: Some("New Book".into()),
            tags: Some(vec![vec!["author".into(), "Bo Li".into()], vec!["summary".into(), "a, b".into()]]),
            ..Default::default()
        };
        let p = plan(&ix, None, ALICE, &e, "", false, 5).unwrap();
        assert_eq!(p.route, EditRoute::Republish);
        assert_eq!((p.title_changed, p.title_before.as_str()), (true, "Book"));
        assert_eq!((p.tags_added.len(), p.tags_removed.len()), (2, 1));
        assert_eq!(p.section.created_at, 11, "newer than the version it replaces");
        assert_eq!(tag(&p.section, "a").len(), 3, "the contents list stays");
        assert_eq!(tag(&p.section, "d")[0][1], "book");
        assert_eq!(tag(&p.section, "T")[0][1], "new-book");
        assert_eq!(tag(&p.section, "N"), vec![&vec!["N".to_string(), "bo-li".into()]]);
        assert!(tag(&p.section, "m").is_empty());
        assert!(plan(&ix, None, BOB, &e, "", false, 5).is_err());
        assert!(plan(&ix, None, ALICE, &SectionEdit::default(), "", false, 5).unwrap().unchanged);
    }
}
