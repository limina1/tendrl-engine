//! Compose payload types for NKBIP-01 publication authoring.
//!
//! These are the pure, frontend-agnostic data structures that turn an
//! in-progress composition into signed Nostr events (kind 30040 indexes +
//! kind 30041 sections). They carry no IO and no rendering concerns — d-tag
//! minting, tag normalization, and `a`-tag coordinate emission all live here
//! so every frontend (web, future emacs/nvim) shares one source of truth.
//!
//! Extracted from the former `tree::state` ratatui TUI state machine as part
//! of the frontend/backend boundary cleanup.

use crate::error::EngineError;
use crate::publication::NAddr;

/// Focus position within compose mode
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ComposeFocus {
    /// Focused on the publication title field
    #[default]
    Title,
    /// Focused on a tag name input (for publication tags)
    TagName,
    /// Focused on a tag value input (for publication tags)
    TagValue,
    /// Focused on a section title (index into sections vec)
    SectionTitle(usize),
    /// Focused on section tags name input
    SectionTagName(usize),
    /// Focused on section tags value input
    SectionTagValue(usize),
    /// Focused on a section content (index into sections vec)
    SectionContent(usize),
}

/// Auto-update mode for publications (NKBIP-01)
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AutoUpdateMode {
    /// Automatically update to newer versions
    #[default]
    Yes,
    /// Ask user before updating
    Ask,
    /// Never auto-update
    No,
}

impl AutoUpdateMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            AutoUpdateMode::Yes => "yes",
            AutoUpdateMode::Ask => "ask",
            AutoUpdateMode::No => "no",
        }
    }
}

/// Tags whose value is prose or a single URL / number: a comma in one is part
/// of the value, never a separator between values.
const SINGLE_VALUE_TAGS: &[&str] = &[
    "title", "summary", "description", "subject", "alt", "image", "published_at",
];

/// A tag entry for compose mode
#[derive(Debug, Clone, Default)]
pub struct TagEntry {
    /// Tag name (e.g., "t" for hashtags, "author", or custom)
    pub name: String,
    /// Tag value (for "tags" name, comma-separated values become multiple "t" tags)
    pub value: String,
    /// Values after the first, for a multi-value tag set in the tags panel
    /// (`["name", value, extra…]`). Only read when `verbatim`.
    pub extra: Vec<String>,
    /// Emit exactly as entered: no `tags` → `t` expansion, no comma split.
    /// Set for tags that arrive as `{name, values}` (the composer's tags
    /// panel); the legacy `[name, value]` pair keeps the inline-syntax rules.
    pub verbatim: bool,
}

impl TagEntry {
    /// A multi-value tag emitted as `[name, values…]`, verbatim.
    pub fn verbatim(name: impl Into<String>, values: Vec<String>) -> Self {
        let mut it = values.into_iter();
        TagEntry {
            name: name.into(),
            value: it.next().unwrap_or_default(),
            extra: it.collect(),
            verbatim: true,
        }
    }
}

/// A compose tag on the wire: the legacy `["name", "value"]` pair (inline
/// syntax rules: `tags` expands to `t`, commas split values) or
/// `{"name": …, "values": […]}` — the tags panel's multi-value form,
/// emitted verbatim as `["name", values…]`.
#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
#[serde(untagged)]
pub enum WireTag {
    Pair(String, String),
    Full { name: String, values: Vec<String> },
}

impl From<&WireTag> for TagEntry {
    fn from(w: &WireTag) -> Self {
        match w {
            WireTag::Pair(name, value) => TagEntry {
                name: name.clone(),
                value: value.clone(),
                ..Default::default()
            },
            WireTag::Full { name, values } => TagEntry::verbatim(name.clone(), values.clone()),
        }
    }
}

impl From<WireTag> for TagEntry {
    fn from(w: WireTag) -> Self {
        TagEntry::from(&w)
    }
}

/// A section being composed (for 30041 events)
#[derive(Debug, Clone)]
pub struct SectionCompose {
    /// Section title (displayed; also emitted as `T` and `title` tags)
    pub title: String,
    /// Section content (the actual text)
    pub content: String,
    /// Section-specific tags
    pub tags: Vec<TagEntry>,
    /// Heading depth — 2 = top-level section (current default), 3+ = nested.
    /// Drives the recursive 30040/30041 emission: any section with deeper
    /// children becomes a 30040 index in addition to its own 30041.
    pub level: u8,
    /// Stable opaque d-tag (nanoid). `None` until first mint; once set it
    /// persists across edits so renaming the title does not break the
    /// addressable identity of the section's 30041 event.
    pub d_tag: Option<String>,
    /// Whether currently in tag creation mode for this section
    pub tag_mode: bool,
    /// Current tag name being typed
    pub current_tag_name: String,
    /// Current tag value being typed
    pub current_tag_value: String,
    /// When set, this item is a *transclude slot* rather than authored content:
    /// the canonical `kind:pubkey:d-tag` coordinate (a 30040/30041) of an
    /// existing event. The emitter places it as an `["a", coord]` in the
    /// enclosing 30040 index at this ordinal position and mints NO 30041 of its
    /// own. See `normalize_slot_coord` and `docs/nostrdown-spec.md`.
    pub slot_coord: Option<String>,
    /// Content-format override for this section (`markdown` | `org` |
    /// `asciidoc` | `plain` or a `text/*` mimetype). `None` = inherit the
    /// publication's [`ComposeState::format`]. Resolved + stamped as the `m`
    /// tag by [`ComposeState::stamp_section_mimetypes`] before emission.
    pub format: Option<String>,
}

impl Default for SectionCompose {
    fn default() -> Self {
        Self {
            title: String::new(),
            content: String::new(),
            tags: Vec::new(),
            level: 2,
            d_tag: None,
            tag_mode: false,
            current_tag_name: String::new(),
            current_tag_value: String::new(),
            slot_coord: None,
            format: None,
        }
    }
}

/// Normalize a transclude target — an `naddr…` or a raw `kind:pubkey:d-tag`
/// coordinate — to a canonical publication coordinate, accepting only the
/// addressable publication kinds *30040 / 30041*. Slots are `a`-tags, so
/// non-addressable events (nevent/note) and other kinds are rejected (use an
/// inline `{{embed:}}` for those). Returns `kind:pubkey:d-tag`, or `None`.
pub fn normalize_slot_coord(target: &str) -> Option<String> {
    let coord = match crate::nip19::decode(target.trim()) {
        Ok(crate::nip19::Decoded::Naddr {
            kind_int,
            pubkey,
            d_tag,
            ..
        }) => format!("{kind_int}:{pubkey}:{d_tag}"),
        _ => target.trim().to_string(),
    };
    let mut parts = coord.splitn(3, ':');
    let kind: u32 = parts.next()?.parse().ok()?;
    let pubkey = parts.next()?;
    let d_tag = parts.next()?;
    let kind_ok = kind == crate::publication::KIND_PUBLICATION_INDEX as u32
        || kind == crate::publication::KIND_PUBLICATION_SECTION as u32;
    let pubkey_ok = pubkey.len() == 64 && pubkey.chars().all(|c| c.is_ascii_hexdigit());
    (kind_ok && pubkey_ok && !d_tag.is_empty()).then_some(coord)
}

/// State for compose mode (NKBIP-01 publications)
///
/// Creates kind 30040 (publication index) and kind 30041 (sections).
/// The 30040 event has NO content - only title, tags, and `a` tag references.
/// The 30041 events contain the actual content.
#[derive(Debug, Clone, Default)]
pub struct ComposeState {
    /// Current focus position
    pub focus: ComposeFocus,
    /// Publication title (displayed; also emitted as `T` and `title` tags)
    pub title: String,
    /// Stable opaque d-tag (nanoid). `None` until first mint; once set it
    /// persists across title edits so the addressable identity of the 30040
    /// index event survives renames. Seeded from `source_publication_addr`
    /// when loading an existing publication for edit.
    pub d_tag: Option<String>,
    /// Output kind. `None`/`Some(30040)` = NKBIP-01 publication (30040 index +
    /// 30041 sections). `Some(k)` for any other addressable kind (NIP-23 blog
    /// 30023, NIP-54 wiki 30818, or custom) marks an *atomic* draft — one event
    /// whose body is the whole compose, not a section graph. Persisted so a
    /// resumed draft reopens in the right mode (cf. NIP-37's `k` tag).
    pub kind: Option<u32>,
    /// Default content format for every section (and the body of an atomic
    /// event): `markdown` | `org` | `asciidoc` | `plain` or a `text/*`
    /// mimetype. Required at publish — the engine refuses to emit a 30041
    /// without a declared format (decision-mimetype-tag.org). Sections may
    /// override via [`SectionCompose::format`].
    pub format: Option<String>,
    /// Tags for the publication (30040)
    pub tags: Vec<TagEntry>,
    /// Sections (30041 events)
    pub sections: Vec<SectionCompose>,
    /// Whether currently in tag creation mode
    pub tag_mode: bool,
    /// Current tag name being typed (in tag mode)
    pub current_tag_name: String,
    /// Current tag value being typed (in tag mode)
    pub current_tag_value: String,
    /// Cursor position within current text field
    pub cursor_pos: usize,
    /// Scroll offset for content display
    pub content_scroll: usize,
    /// Whether to show the event preview panel
    pub show_preview: bool,
    /// Auto-update preference for the publication
    pub auto_update: AutoUpdateMode,
}

/// Replace (or add) the `["m", <mimetype>]` tag in a compose tag list.
pub fn stamp_mimetype(tags: &mut Vec<TagEntry>, mimetype: &str) {
    tags.retain(|t| t.name != "m");
    tags.push(TagEntry {
        name: "m".to_string(),
        value: mimetype.to_string(),
        ..Default::default()
    });
}

/// Resolve the content format a section/event declares: its own override,
/// else the publication default. Canonicalizes short names and aliases
/// (`crate::mimetype::canonical`). `Err` when nothing is declared or the
/// value is not a known text markup — publishing never guesses.
pub fn resolve_format(own: Option<&str>, default: Option<&str>) -> Result<&'static str, EngineError> {
    let raw = own
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or(default.map(str::trim).filter(|s| !s.is_empty()))
        .ok_or_else(|| {
            EngineError::BadRequest(
                "`format` is required: declare the content format (markdown | org | asciidoc | plain, \
                 or a text/* mimetype) — the engine stamps it as the `m` tag on every section"
                    .into(),
            )
        })?;
    crate::mimetype::canonical(raw).ok_or_else(|| {
        EngineError::BadRequest(format!(
            "unknown content format {raw:?}: expected markdown | org | asciidoc | plain \
             (or text/markdown | text/org | text/asciidoc | text/plain)"
        ))
    })
}

impl ComposeState {
    /// Create a new empty compose state
    pub fn new() -> Self {
        Self::default()
    }

    /// Stamp every content-bearing section with its resolved `m` mimetype
    /// tag (own override, else [`Self::format`]). Transclude slots mint no
    /// 30041 and are skipped. The index (`self.tags`) is never stamped —
    /// `m` describes section content, and tendrl writes nothing on 30040s.
    /// Call before any builder; `Err` aborts the publish with a 400.
    pub fn stamp_section_mimetypes(&mut self) -> Result<(), EngineError> {
        let default = self.format.clone();
        for sc in &mut self.sections {
            if sc.slot_coord.is_some() {
                continue;
            }
            let m = resolve_format(sc.format.as_deref(), default.as_deref())?;
            stamp_mimetype(&mut sc.tags, m);
        }
        Ok(())
    }

    /// Reset the compose state for a new composition
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Toggle the preview panel visibility
    pub fn toggle_preview(&mut self) {
        self.show_preview = !self.show_preview;
    }

    /// Get the current text field content based on focus
    pub fn current_text(&self) -> &str {
        match self.focus {
            ComposeFocus::Title => &self.title,
            ComposeFocus::TagName => &self.current_tag_name,
            ComposeFocus::TagValue => &self.current_tag_value,
            ComposeFocus::SectionTitle(idx) => {
                self.sections.get(idx).map(|s| s.title.as_str()).unwrap_or("")
            }
            ComposeFocus::SectionTagName(idx) => {
                self.sections.get(idx).map(|s| s.current_tag_name.as_str()).unwrap_or("")
            }
            ComposeFocus::SectionTagValue(idx) => {
                self.sections.get(idx).map(|s| s.current_tag_value.as_str()).unwrap_or("")
            }
            ComposeFocus::SectionContent(idx) => {
                self.sections.get(idx).map(|s| s.content.as_str()).unwrap_or("")
            }
        }
    }

    /// Get a mutable reference to the current text field
    pub fn current_text_mut(&mut self) -> Option<&mut String> {
        match self.focus {
            ComposeFocus::Title => Some(&mut self.title),
            ComposeFocus::TagName => Some(&mut self.current_tag_name),
            ComposeFocus::TagValue => Some(&mut self.current_tag_value),
            ComposeFocus::SectionTitle(idx) => {
                self.sections.get_mut(idx).map(|s| &mut s.title)
            }
            ComposeFocus::SectionTagName(idx) => {
                self.sections.get_mut(idx).map(|s| &mut s.current_tag_name)
            }
            ComposeFocus::SectionTagValue(idx) => {
                self.sections.get_mut(idx).map(|s| &mut s.current_tag_value)
            }
            ComposeFocus::SectionContent(idx) => {
                self.sections.get_mut(idx).map(|s| &mut s.content)
            }
        }
    }

    /// Check if currently in any tag editing mode (publication or section tags)
    pub fn is_in_tag_mode(&self) -> bool {
        matches!(
            self.focus,
            ComposeFocus::TagName
                | ComposeFocus::TagValue
                | ComposeFocus::SectionTagName(_)
                | ComposeFocus::SectionTagValue(_)
        ) || self.tag_mode
    }

    /// Insert a character at the cursor position
    pub fn insert_char(&mut self, c: char) {
        let pos = self.cursor_pos;
        if let Some(text) = self.current_text_mut() {
            let pos = pos.min(text.len());
            text.insert(pos, c);
            self.cursor_pos = pos + 1;
        }
    }

    /// Delete character before cursor (backspace)
    pub fn delete_char(&mut self) {
        if self.cursor_pos > 0 {
            let pos = self.cursor_pos;
            if let Some(text) = self.current_text_mut() {
                let pos = pos.min(text.len());
                if pos > 0 {
                    text.remove(pos - 1);
                    self.cursor_pos = pos - 1;
                }
            }
        }
    }

    /// Delete character at cursor (delete key)
    pub fn delete_char_forward(&mut self) {
        let pos = self.cursor_pos;
        if let Some(text) = self.current_text_mut() {
            let pos = pos.min(text.len());
            if pos < text.len() {
                text.remove(pos);
            }
        }
    }

    /// Move cursor left
    pub fn cursor_left(&mut self) {
        if self.cursor_pos > 0 {
            self.cursor_pos -= 1;
        }
    }

    /// Move cursor right
    pub fn cursor_right(&mut self) {
        let len = self.current_text().len();
        if self.cursor_pos < len {
            self.cursor_pos += 1;
        }
    }

    /// Move cursor to beginning
    pub fn cursor_home(&mut self) {
        self.cursor_pos = 0;
    }

    /// Move cursor to end
    pub fn cursor_end(&mut self) {
        self.cursor_pos = self.current_text().len();
    }

    /// Move to next field
    /// Flow: Title -> [Tags if tag_mode] -> Section Title -> [Section Tags if tag_mode] -> Section Content -> next section...
    pub fn next_field(&mut self) {
        match self.focus {
            ComposeFocus::Title => {
                if self.tag_mode {
                    self.focus = ComposeFocus::TagName;
                } else if !self.sections.is_empty() {
                    self.focus = ComposeFocus::SectionTitle(0);
                } else {
                    // No sections yet, stay on title
                    self.focus = ComposeFocus::Title;
                }
            }
            ComposeFocus::TagName => {
                self.focus = ComposeFocus::TagValue;
            }
            ComposeFocus::TagValue => {
                // Add the current tag if both name and value are non-empty
                if !self.current_tag_name.is_empty() && !self.current_tag_value.is_empty() {
                    self.tags.push(TagEntry {
                        name: self.current_tag_name.clone(),
                        value: self.current_tag_value.clone(),
                        ..Default::default()
                    });
                    self.current_tag_name.clear();
                    self.current_tag_value.clear();
                }
                self.focus = ComposeFocus::TagName;
            }
            ComposeFocus::SectionTitle(idx) => {
                // Check if this section has tag mode enabled
                if self.sections.get(idx).map(|s| s.tag_mode).unwrap_or(false) {
                    self.focus = ComposeFocus::SectionTagName(idx);
                } else {
                    self.focus = ComposeFocus::SectionContent(idx);
                }
            }
            ComposeFocus::SectionTagName(idx) => {
                self.focus = ComposeFocus::SectionTagValue(idx);
            }
            ComposeFocus::SectionTagValue(idx) => {
                // Add the tag to the section
                if let Some(section) = self.sections.get_mut(idx) {
                    if !section.current_tag_name.is_empty() && !section.current_tag_value.is_empty() {
                        section.tags.push(TagEntry {
                            name: section.current_tag_name.clone(),
                            value: section.current_tag_value.clone(),
                            ..Default::default()
                        });
                        section.current_tag_name.clear();
                        section.current_tag_value.clear();
                    }
                }
                self.focus = ComposeFocus::SectionTagName(idx);
            }
            ComposeFocus::SectionContent(idx) => {
                if idx + 1 < self.sections.len() {
                    self.focus = ComposeFocus::SectionTitle(idx + 1);
                } else {
                    self.focus = ComposeFocus::Title;
                }
            }
        }
        self.cursor_pos = self.current_text().len();
    }

    /// Move to previous field
    pub fn prev_field(&mut self) {
        match self.focus {
            ComposeFocus::Title => {
                if !self.sections.is_empty() {
                    let last_idx = self.sections.len() - 1;
                    self.focus = ComposeFocus::SectionContent(last_idx);
                }
                // No sections, stay on title
            }
            ComposeFocus::TagName => {
                // In tag mode, Shift+Tab deletes last tag
                if !self.tags.is_empty() {
                    self.tags.pop();
                } else {
                    self.focus = ComposeFocus::Title;
                    self.tag_mode = false;
                }
            }
            ComposeFocus::TagValue => {
                self.focus = ComposeFocus::TagName;
            }
            ComposeFocus::SectionTitle(idx) => {
                if idx > 0 {
                    self.focus = ComposeFocus::SectionContent(idx - 1);
                } else if self.tag_mode {
                    self.focus = ComposeFocus::TagName;
                } else {
                    self.focus = ComposeFocus::Title;
                }
            }
            ComposeFocus::SectionTagName(idx) => {
                // Delete last section tag or exit section tag mode
                if let Some(section) = self.sections.get_mut(idx) {
                    if !section.tags.is_empty() {
                        section.tags.pop();
                    } else {
                        section.tag_mode = false;
                        self.focus = ComposeFocus::SectionTitle(idx);
                    }
                }
            }
            ComposeFocus::SectionTagValue(idx) => {
                self.focus = ComposeFocus::SectionTagName(idx);
            }
            ComposeFocus::SectionContent(idx) => {
                // Check if section has tag mode
                if self.sections.get(idx).map(|s| s.tag_mode).unwrap_or(false) {
                    self.focus = ComposeFocus::SectionTagName(idx);
                } else {
                    self.focus = ComposeFocus::SectionTitle(idx);
                }
            }
        }
        self.cursor_pos = self.current_text().len();
    }

    /// Enter tag creation mode (for publication or current section)
    pub fn enter_tag_mode(&mut self) {
        match self.focus {
            ComposeFocus::SectionTitle(idx) | ComposeFocus::SectionContent(idx) => {
                // Enter section tag mode
                if let Some(section) = self.sections.get_mut(idx) {
                    section.tag_mode = true;
                    self.focus = ComposeFocus::SectionTagName(idx);
                }
            }
            _ => {
                // Enter publication tag mode
                self.tag_mode = true;
                self.focus = ComposeFocus::TagName;
            }
        }
        self.cursor_pos = 0;
    }

    /// Exit tag creation mode
    pub fn exit_tag_mode(&mut self) {
        match self.focus {
            ComposeFocus::SectionTagName(idx) | ComposeFocus::SectionTagValue(idx) => {
                // Exit section tag mode
                if let Some(section) = self.sections.get_mut(idx) {
                    if !section.current_tag_name.is_empty() && !section.current_tag_value.is_empty() {
                        section.tags.push(TagEntry {
                            name: section.current_tag_name.clone(),
                            value: section.current_tag_value.clone(),
                            ..Default::default()
                        });
                    }
                    section.current_tag_name.clear();
                    section.current_tag_value.clear();
                    section.tag_mode = false;
                }
                self.focus = ComposeFocus::SectionContent(idx);
            }
            _ => {
                // Exit publication tag mode
                if !self.current_tag_name.is_empty() && !self.current_tag_value.is_empty() {
                    self.tags.push(TagEntry {
                        name: self.current_tag_name.clone(),
                        value: self.current_tag_value.clone(),
                        ..Default::default()
                    });
                }
                self.current_tag_name.clear();
                self.current_tag_value.clear();
                self.tag_mode = false;
                // Go to first section, or create one if none exist
                if self.sections.is_empty() {
                    self.sections.push(SectionCompose::default());
                }
                self.focus = ComposeFocus::SectionTitle(0);
            }
        }
        self.cursor_pos = self.current_text().len();
    }

    /// Add a new section
    pub fn add_section(&mut self) {
        let new_idx = self.sections.len();
        self.sections.push(SectionCompose::default());
        self.focus = ComposeFocus::SectionTitle(new_idx);
        self.cursor_pos = 0;
    }

    /// Remove the last section
    pub fn remove_section(&mut self) {
        if !self.sections.is_empty() {
            self.sections.pop();
            // Adjust focus if needed
            match self.focus {
                ComposeFocus::SectionTitle(idx)
                | ComposeFocus::SectionTagName(idx)
                | ComposeFocus::SectionTagValue(idx)
                | ComposeFocus::SectionContent(idx) => {
                    if idx >= self.sections.len() {
                        if self.sections.is_empty() {
                            self.focus = ComposeFocus::Title;
                        } else {
                            self.focus = ComposeFocus::SectionContent(self.sections.len() - 1);
                        }
                    }
                }
                _ => {}
            }
            self.cursor_pos = self.current_text().len();
        }
    }

    /// Insert a newline in content fields
    pub fn insert_newline(&mut self) {
        match self.focus {
            ComposeFocus::SectionContent(_) => {
                self.insert_char('\n');
            }
            _ => {
                // In other fields, newline moves to next field
                self.next_field();
            }
        }
    }

    /// Generate a d-tag from a title by normalizing it
    /// - Lowercase
    /// - Replace spaces with hyphens
    /// - Remove non-alphanumeric characters (except hyphens)
    /// - Collapse multiple hyphens
    pub fn generate_d_tag(title: &str) -> String {
        let normalized: String = title
            .to_lowercase()
            .chars()
            .map(|c| {
                if c.is_alphanumeric() {
                    c
                } else if c.is_whitespace() || c == '-' || c == '_' {
                    '-'
                } else {
                    '-'
                }
            })
            .collect();

        // Collapse multiple hyphens and trim
        let mut result = String::new();
        let mut last_was_hyphen = false;
        for c in normalized.chars() {
            if c == '-' {
                if !last_was_hyphen && !result.is_empty() {
                    result.push(c);
                    last_was_hyphen = true;
                }
            } else {
                result.push(c);
                last_was_hyphen = false;
            }
        }
        // Trim trailing hyphen
        result.trim_end_matches('-').to_string()
    }

    /// An own `d` row in the publication's tags is its identifier, not a
    /// custom tag: move it to `d_tag`.
    pub fn absorb_identifier(&mut self) {
        if let Some(d) = crate::publication::article::take_identifier(&mut self.tags) {
            self.d_tag = Some(d);
        }
    }

    /// Get the publication d-tag, minting one on first call.
    ///
    /// The d-tag is an opaque nanoid (21-char URL-safe) so the publication's
    /// addressable identity is decoupled from the title and survives renames.
    /// Once minted, the value is stored on `self.d_tag` and returned on every
    /// subsequent call. Seed `self.d_tag` from a loaded event when entering
    /// edit mode so re-publishing updates that event rather than forking.
    pub fn publication_d_tag(&mut self) -> String {
        self.d_tag
            .get_or_insert_with(crate::publication::mint_d_tag)
            .clone()
    }

    /// Read-only variant: returns the publication d-tag if one has been
    /// minted, otherwise `None`. Use this for preview / display code paths
    /// that should not have the side-effect of minting.
    pub fn publication_d_tag_or_pending(&self) -> Option<&str> {
        self.d_tag.as_deref()
    }

    /// Get a section's d-tag, minting one on first call.
    ///
    /// Each section carries its own stable nanoid so child events can outlive
    /// title or position changes. Out-of-range indices return a deterministic
    /// `"pending-s{idx}"` placeholder rather than panicking — this only
    /// surfaces in preview paths before the section list is finalised.
    pub fn section_d_tag(&mut self, section_idx: usize) -> String {
        match self.sections.get_mut(section_idx) {
            Some(section) => section
                .d_tag
                .get_or_insert_with(crate::publication::mint_d_tag)
                .clone(),
            None => format!("pending-s{}", section_idx),
        }
    }

    /// Read-only variant for previews — returns the section d-tag only if
    /// one has been minted.
    pub fn section_d_tag_or_pending(&self, section_idx: usize) -> Option<&str> {
        self.sections.get(section_idx).and_then(|s| s.d_tag.as_deref())
    }

    /// Convert tags to the format expected by Nostr events
    ///
    /// Syntax:
    /// - `[tags] [val1, val2]` → `["t", "val1"]`, `["t", "val2"]` (expands to multiple t tags)
    /// - `[name] [val1, val2, val3]` → `["name", "val1", "val2", "val3"]` (multi-value single tag)
    /// - `[name] [value]` → `["name", "value"]` (simple tag)
    ///
    /// `SINGLE_VALUE_TAGS` are never split on commas, and `summary` is always
    /// one string: values an earlier split left behind are joined back. A tag
    /// with no name is dropped; one with no value is the bare `["name"]`.
    pub fn tags_to_nostr_format(tags: &[TagEntry]) -> Vec<Vec<String>> {
        let mut result = Vec::new();
        for tag in tags {
            if tag.name.trim().is_empty() {
                continue;
            }
            if tag.verbatim {
                let mut row = vec![tag.name.clone()];
                if !tag.value.is_empty() || !tag.extra.is_empty() {
                    row.push(tag.value.clone());
                    row.extend(tag.extra.iter().cloned());
                }
                if tag.name == "summary" && row.len() > 2 {
                    row = vec![tag.name.clone(), row[1..].join(", ")];
                }
                result.push(row);
            } else if tag.name == "tags" {
                // Special case: "tags" expands comma-separated values into individual "t" tags
                for t in tag.value.split(',') {
                    let t = t.trim();
                    if !t.is_empty() {
                        result.push(vec!["t".to_string(), t.to_string()]);
                    }
                }
            } else if tag.value.contains(',') && !SINGLE_VALUE_TAGS.contains(&tag.name.as_str()) {
                // Multi-value tag: [name] [val1, val2, val3] → ["name", "val1", "val2", "val3"]
                let mut tag_vec = vec![tag.name.clone()];
                for v in tag.value.split(',') {
                    let v = v.trim();
                    if !v.is_empty() {
                        tag_vec.push(v.to_string());
                    }
                }
                result.push(tag_vec);
            } else {
                // Simple tag: [name] [value] → ["name", "value"]
                result.push(vec![tag.name.clone(), tag.value.clone()]);
            }
        }
        result
    }

    /// NKBIP-01 `N` tags: the indexable twin of `author`, as `T` is of
    /// `title` — one `["N", <slug>]` per author value in the converted
    /// custom tags (multi-value `author` tags contribute one each),
    /// normalized like a d-tag and deduped. The raw `author` tag is
    /// kept alongside; `N` never replaces it.
    pub fn author_n_tags(nostr_tags: &[Vec<String>]) -> Vec<Vec<String>> {
        let mut out: Vec<Vec<String>> = Vec::new();
        for tag in nostr_tags {
            if tag.first().map(String::as_str) != Some("author") {
                continue;
            }
            for value in tag.iter().skip(1) {
                let slug = Self::generate_d_tag(value);
                if !slug.is_empty() && !out.iter().any(|t| t[1] == slug) {
                    out.push(vec!["N".to_string(), slug]);
                }
            }
        }
        out
    }

    /// Check if there's any content to publish
    /// For NKBIP-01, we need at least a title and one section
    pub fn has_content(&self) -> bool {
        !self.title.is_empty() && !self.sections.is_empty()
    }

    /// Check if ready to publish (has title and at least one section with content)
    pub fn is_ready_to_publish(&self) -> bool {
        !self.title.is_empty()
            && !self.sections.is_empty()
            && self.sections.iter().all(|s| !s.title.is_empty() && !s.content.is_empty())
    }

    /// Generate a preview of the current event based on focus
    /// - When focused on publication fields (Title, Tags) → shows 30040 event
    /// - When focused on section fields → shows that section's 30041 event
    ///
    /// Takes `&mut self` so the preview can show real d-tags — they are
    /// lazily minted on first call to `publication_d_tag`/`section_d_tag`
    /// and persist for the lifetime of the compose state.
    pub fn preview_event_json(&mut self) -> String {
        self.preview_event_json_with_pubkey(None)
    }

    /// Generate a preview of the current event with an optional pubkey
    pub fn preview_event_json_with_pubkey(&mut self, pubkey: Option<&str>) -> String {
        use std::time::{SystemTime, UNIX_EPOCH};

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);

        // Determine which event to show based on focus
        let section_idx = match self.focus {
            ComposeFocus::SectionTitle(idx)
            | ComposeFocus::SectionTagName(idx)
            | ComposeFocus::SectionTagValue(idx)
            | ComposeFocus::SectionContent(idx) => Some(idx),
            _ => None,
        };

        if let Some(idx) = section_idx {
            // Show the section's 30041 event
            self.preview_section_json(idx, now, pubkey)
        } else {
            // Show the publication's 30040 event
            self.preview_publication_json(now, pubkey)
        }
    }

    /// Generate JSON for the 30040 publication event
    fn preview_publication_json(&mut self, now: u64, pubkey: Option<&str>) -> String {
        use serde_json::{json, Value};

        let pub_d_tag = self.publication_d_tag();
        let pubkey_display = pubkey.unwrap_or("<not signed in>");

        // Build section `a` tag references
        let mut section_a_tags: Vec<Value> = Vec::new();
        for i in 0..self.sections.len() {
            let section_d_tag = self.section_d_tag(i);
            let a_tag_pubkey = pubkey.unwrap_or("<pubkey>");
            section_a_tags.push(json!(["a", format!("30041:{}:{}", a_tag_pubkey, section_d_tag), ""]));
        }

        // Build publication tags
        let mut pub_tags: Vec<Value> = vec![
            json!(["d", &pub_d_tag]),
        ];

        if !self.title.is_empty() {
            // `title` = raw display; `T` = normalized slug for `#T` queries.
            pub_tags.push(json!(["title", &self.title]));
            pub_tags.push(json!(["T", Self::generate_d_tag(&self.title)]));
        }

        // Add custom tags, plus `N` twins for any `author` tags
        let custom_tags = Self::tags_to_nostr_format(&self.tags);
        for tag_vec in &custom_tags {
            pub_tags.push(json!(tag_vec));
        }
        for tag_vec in Self::author_n_tags(&custom_tags) {
            pub_tags.push(json!(tag_vec));
        }

        // Add section references
        pub_tags.extend(section_a_tags);

        // Add auto-update tag
        pub_tags.push(json!(["auto-update", self.auto_update.as_str()]));

        let pub_event = json!({
            "id": "<unsigned>",
            "pubkey": pubkey_display,
            "created_at": now,
            "kind": 30040,
            "tags": pub_tags,
            "content": "",  // MUST be empty for 30040
            "sig": "<unsigned>"
        });

        serde_json::to_string_pretty(&pub_event).unwrap_or_else(|_| "{}".to_string())
    }

    /// Generate JSON for a section's 30041 event
    fn preview_section_json(&mut self, idx: usize, now: u64, pubkey: Option<&str>) -> String {
        use serde_json::{json, Value};

        // Mint the d-tag first so the immutable borrow below doesn't
        // conflict with the &mut needed for minting.
        let section_d_tag = self.section_d_tag(idx);
        let section = match self.sections.get(idx) {
            Some(s) => s,
            None => return "{}".to_string(),
        };
        let pubkey_display = pubkey.unwrap_or("<not signed in>");

        // Build section tags
        let mut section_tags: Vec<Value> = vec![
            json!(["d", &section_d_tag]),
        ];

        if !section.title.is_empty() {
            // `title` = raw display; `T` = normalized slug for `#T` queries.
            section_tags.push(json!(["title", &section.title]));
            section_tags.push(json!(["T", Self::generate_d_tag(&section.title)]));
        }

        // Add section-specific tags, plus `N` twins for any `author` tags
        let custom_tags = Self::tags_to_nostr_format(&section.tags);
        for tag_vec in &custom_tags {
            section_tags.push(json!(tag_vec));
        }
        for tag_vec in Self::author_n_tags(&custom_tags) {
            section_tags.push(json!(tag_vec));
        }

        let section_event = json!({
            "id": "<unsigned>",
            "pubkey": pubkey_display,
            "created_at": now,
            "kind": 30041,
            "tags": section_tags,
            "content": &section.content,
            "sig": "<unsigned>"
        });

        serde_json::to_string_pretty(&section_event).unwrap_or_else(|_| "{}".to_string())
    }
}

// --- Block-based Compose Model ---

/// The kind of a compose block
#[derive(Debug, Clone)]
pub enum BlockKind {
    /// User-authored editable content
    Editable { content: String, cursor: usize },
    /// Read-only reference to someone else's section
    Imported {
        source_addr: NAddr,
        content: String,
        author: String,
        fork_requested: bool,
    },
    /// Editable copy of someone else's section, with lineage
    Forked {
        original_addr: NAddr,
        content: String,
        cursor: usize,
        original_author: String,
    },
}

/// A single block in a block-based composition
#[derive(Debug, Clone)]
pub struct ComposeBlock {
    pub block_id: usize,
    pub kind: BlockKind,
    pub title: String,
    pub tags: Vec<TagEntry>,
    pub collapsed: bool,
    /// Stable opaque d-tag (nanoid) for the 30041 this block emits. `None`
    /// until first mint; once set it persists so re-publishing replaces the
    /// same addressable event. Imported blocks never use it — the index
    /// references the original's own coordinate.
    pub d_tag: Option<String>,
    /// Content-format override for this block (see [`SectionCompose::format`]).
    pub format: Option<String>,
}

impl ComposeBlock {
    /// Returns the content from any block variant
    pub fn content(&self) -> &str {
        match &self.kind {
            BlockKind::Editable { content, .. } => content,
            BlockKind::Imported { content, .. } => content,
            BlockKind::Forked { content, .. } => content,
        }
    }

    /// Returns true for Editable and Forked blocks
    pub fn is_editable(&self) -> bool {
        matches!(self.kind, BlockKind::Editable { .. } | BlockKind::Forked { .. })
    }

    /// Returns cursor position for editable block kinds
    pub fn cursor(&self) -> Option<usize> {
        match &self.kind {
            BlockKind::Editable { cursor, .. } => Some(*cursor),
            BlockKind::Forked { cursor, .. } => Some(*cursor),
            BlockKind::Imported { .. } => None,
        }
    }
}

/// State for block-based composition (supports mixed editable/imported/forked blocks)
pub struct ComposeBlockState {
    pub blocks: Vec<ComposeBlock>,
    pub block_cursor: usize,
    next_block_id: usize,
    pub title: String,
    /// Stable opaque d-tag (nanoid) for the publication's 30040 — same
    /// identity model as `ComposeState::d_tag`: `None` until first mint,
    /// then persistent so title edits never break the addressable identity.
    pub d_tag: Option<String>,
    pub tags: Vec<TagEntry>,
    /// Default content format for every block that emits a 30041 — see
    /// [`ComposeState::format`].
    pub format: Option<String>,
    pub auto_update: AutoUpdateMode,
    /// When this draft was seeded from an existing 30040, this is its NAddr.
    /// Used to emit a `fork`-marker `a` tag on the new publication index so
    /// the lineage is queryable per NIP-54.
    pub source_publication_addr: Option<NAddr>,
    /// Event id of the specific 30040 version we forked from. Used to emit
    /// the matching `fork`-marker `e` tag.
    pub source_publication_event_id: Option<String>,
}

impl ComposeBlockState {
    pub fn new() -> Self {
        Self {
            blocks: Vec::new(),
            block_cursor: 0,
            next_block_id: 0,
            title: String::new(),
            d_tag: None,
            tags: Vec::new(),
            format: None,
            auto_update: AutoUpdateMode::default(),
            source_publication_addr: None,
            source_publication_event_id: None,
        }
    }

    /// Block-draft twin of [`ComposeState::stamp_section_mimetypes`]:
    /// `Editable` and `Forked` blocks emit a 30041 and get their resolved `m`
    /// tag; `Imported` blocks emit no event and are skipped.
    pub fn stamp_block_mimetypes(&mut self) -> Result<(), EngineError> {
        let default = self.format.clone();
        for b in &mut self.blocks {
            if matches!(b.kind, BlockKind::Imported { .. }) {
                continue;
            }
            let m = resolve_format(b.format.as_deref(), default.as_deref())?;
            stamp_mimetype(&mut b.tags, m);
        }
        Ok(())
    }

    /// Append an empty editable block
    pub fn add_editable(&mut self) {
        let id = self.next_block_id;
        self.next_block_id += 1;
        self.blocks.push(ComposeBlock {
            block_id: id,
            kind: BlockKind::Editable {
                content: String::new(),
                cursor: 0,
            },
            title: String::new(),
            tags: Vec::new(),
            collapsed: false,
            d_tag: None,
            format: None,
        });
        self.block_cursor = self.blocks.len() - 1;
    }

    /// Append an imported (read-only reference) block
    pub fn add_imported(&mut self, addr: NAddr, content: String, author: String, title: String) {
        let id = self.next_block_id;
        self.next_block_id += 1;
        self.blocks.push(ComposeBlock {
            block_id: id,
            kind: BlockKind::Imported {
                source_addr: addr,
                content,
                author,
                fork_requested: false,
            },
            title,
            tags: Vec::new(),
            collapsed: false,
            d_tag: None,
            format: None,
        });
        self.block_cursor = self.blocks.len() - 1;
    }

    /// Toggle a block between Imported and Forked states.
    ///
    /// Imported → Forked: copies content, resets cursor.
    /// Forked → Imported: only if content is unchanged from original.
    pub fn toggle_fork(&mut self, idx: usize) {
        let block = match self.blocks.get_mut(idx) {
            Some(b) => b,
            None => return,
        };
        match block.kind.clone() {
            BlockKind::Imported {
                source_addr,
                content,
                author,
                ..
            } => {
                block.kind = BlockKind::Forked {
                    original_addr: source_addr,
                    content: content.clone(),
                    cursor: 0,
                    original_author: author,
                };
            }
            BlockKind::Forked {
                original_addr,
                content,
                original_author,
                ..
            } => {
                // Only revert if content is unchanged (would need original content)
                // For now, always allow back-toggle
                block.kind = BlockKind::Imported {
                    source_addr: original_addr,
                    content,
                    author: original_author,
                    fork_requested: false,
                };
            }
            BlockKind::Editable { .. } => {} // no-op for editable blocks
        }
    }

    /// Move a block up in the list
    pub fn move_block_up(&mut self, idx: usize) {
        if idx > 0 && idx < self.blocks.len() {
            self.blocks.swap(idx, idx - 1);
            if self.block_cursor == idx {
                self.block_cursor = idx - 1;
            }
        }
    }

    /// Move a block down in the list
    pub fn move_block_down(&mut self, idx: usize) {
        if idx + 1 < self.blocks.len() {
            self.blocks.swap(idx, idx + 1);
            if self.block_cursor == idx {
                self.block_cursor = idx + 1;
            }
        }
    }

    /// Remove a block, clamping the cursor
    pub fn remove_block(&mut self, idx: usize) {
        if idx < self.blocks.len() {
            self.blocks.remove(idx);
            if self.blocks.is_empty() {
                self.block_cursor = 0;
            } else if self.block_cursor >= self.blocks.len() {
                self.block_cursor = self.blocks.len() - 1;
            }
        }
    }

    /// Check if ready to publish (has title + at least one block)
    pub fn is_ready_to_publish(&self) -> bool {
        !self.title.is_empty() && !self.blocks.is_empty()
    }

    /// See [`ComposeState::absorb_identifier`].
    pub fn absorb_identifier(&mut self) {
        if let Some(d) = crate::publication::article::take_identifier(&mut self.tags) {
            self.d_tag = Some(d);
        }
    }

    /// Get the publication d-tag, minting an opaque nanoid on first call —
    /// the same identity model as `ComposeState::publication_d_tag`. Seed
    /// `self.d_tag` when re-publishing an existing 30040 so it replaces
    /// rather than forks.
    pub fn publication_d_tag(&mut self) -> String {
        self.d_tag
            .get_or_insert_with(crate::publication::mint_d_tag)
            .clone()
    }

    /// Get a block's d-tag, minting an opaque nanoid on first call. Only
    /// Editable and Forked blocks emit a 30041 that uses it — a fork copy
    /// gets a fresh identity of its own; lineage lives in the `fork`-marker
    /// `a` tag, not the d-tag. Out-of-range indices return a deterministic
    /// placeholder rather than panicking.
    pub fn block_d_tag(&mut self, idx: usize) -> String {
        match self.blocks.get_mut(idx) {
            Some(block) => block
                .d_tag
                .get_or_insert_with(crate::publication::mint_d_tag)
                .clone(),
            None => format!("pending-b{}", idx),
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn wire_tags_keep_pairs_legacy_and_full_tags_verbatim() {
        let wire: Vec<WireTag> = serde_json::from_str(
            r#"[["tags","a, b"],{"name":"summary","values":["one, two"]},{"name":"r","values":["wss://x","read"]},["l","p, q"]]"#,
        )
        .unwrap();
        let tags: Vec<TagEntry> = wire.iter().map(TagEntry::from).collect();
        let row = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            ComposeState::tags_to_nostr_format(&tags),
            vec![
                row(&["t", "a"]),
                row(&["t", "b"]),
                row(&["summary", "one, two"]),
                row(&["r", "wss://x", "read"]),
                row(&["l", "p", "q"]),
            ]
        );
    }

    #[test]
    fn prose_tags_stay_one_string() {
        let wire: Vec<WireTag> = serde_json::from_str(
            r#"[["summary","one, two, three"],["image","https://x/a,b.png"],{"name":"summary","values":["one","two"]},{"name":"-","values":[]},{"name":"","values":["x"]}]"#,
        )
        .unwrap();
        let tags: Vec<TagEntry> = wire.iter().map(TagEntry::from).collect();
        let row = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            ComposeState::tags_to_nostr_format(&tags),
            vec![
                row(&["summary", "one, two, three"]),
                row(&["image", "https://x/a,b.png"]),
                row(&["summary", "one, two"]),
                row(&["-"]),
            ]
        );
    }

    use super::*;

    fn m_of(tags: &[TagEntry]) -> Vec<String> {
        tags.iter().filter(|t| t.name == "m").map(|t| t.value.clone()).collect()
    }

    #[test]
    fn stamp_mimetype_replaces_rather_than_duplicates() {
        let mut tags = vec![
            TagEntry { name: "t".into(), value: "x".into(), ..Default::default() },
            TagEntry { name: "m".into(), value: "text/org".into(), ..Default::default() },
        ];
        stamp_mimetype(&mut tags, "text/markdown");
        assert_eq!(m_of(&tags), vec!["text/markdown"]);
        assert_eq!(tags.len(), 2, "the other tag survives");
    }

    #[test]
    fn resolve_format_override_default_aliases_and_errors() {
        assert_eq!(resolve_format(Some("org"), Some("markdown")).unwrap(), "text/org");
        assert_eq!(resolve_format(None, Some("markdown")).unwrap(), "text/markdown");
        assert_eq!(resolve_format(Some("text/x-asciidoc"), None).unwrap(), "text/asciidoc");
        assert_eq!(resolve_format(Some("  "), Some("plain")).unwrap(), "text/plain");
        assert!(resolve_format(None, None).is_err(), "nothing declared → refuse");
        assert!(resolve_format(Some("html"), None).is_err(), "unknown → refuse");
        assert!(resolve_format(Some("application/json"), None).is_err());
    }

    #[test]
    fn stamp_section_mimetypes_stamps_sections_only_and_skips_slots() {
        let mut compose = ComposeState {
            format: Some("markdown".into()),
            tags: vec![TagEntry { name: "t".into(), value: "nostr".into(), ..Default::default() }],
            sections: vec![
                SectionCompose { title: "A".into(), ..Default::default() },
                SectionCompose { title: "B".into(), format: Some("org".into()), ..Default::default() },
                SectionCompose {
                    title: "slot".into(),
                    slot_coord: Some(format!("30041:{}:x", "ab".repeat(32))),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        compose.stamp_section_mimetypes().unwrap();
        assert_eq!(m_of(&compose.sections[0].tags), vec!["text/markdown"]);
        assert_eq!(m_of(&compose.sections[1].tags), vec!["text/org"], "override wins");
        assert!(m_of(&compose.sections[2].tags).is_empty(), "slots mint no 30041");
        assert!(m_of(&compose.tags).is_empty(), "the index is never stamped");

        // No default and no override on a content section → refused.
        let mut bare = ComposeState {
            sections: vec![SectionCompose::default()],
            ..Default::default()
        };
        assert!(bare.stamp_section_mimetypes().is_err());
    }

    #[test]
    fn stamp_block_mimetypes_skips_imported_blocks() {
        let mut state = ComposeBlockState::new();
        state.format = Some("asciidoc".into());
        state.add_editable();
        state.add_imported(
            NAddr::new(30041, &"ab".repeat(32), "orig"),
            "text".into(),
            "alice".into(),
            "Orig".into(),
        );
        state.blocks[0].format = Some("plain".into());
        state.stamp_block_mimetypes().unwrap();
        assert_eq!(m_of(&state.blocks[0].tags), vec!["text/plain"]);
        assert!(m_of(&state.blocks[1].tags).is_empty(), "imported emits no event");
    }

    #[test]
    fn normalize_slot_coord_accepts_only_30040_30041() {
        let pk = "ab".repeat(32);
        // naddr to a 30041 → canonical coordinate.
        let naddr = crate::nip19::encode_naddr(30041, &pk, "sec-1", &[]).unwrap();
        assert_eq!(
            normalize_slot_coord(&naddr),
            Some(format!("30041:{pk}:sec-1"))
        );
        // raw 30040 coordinate passes through.
        let coord = format!("30040:{pk}:my-index");
        assert_eq!(normalize_slot_coord(&coord), Some(coord.clone()));
        // wrong kinds and junk are rejected (slots are 30040/30041 only).
        assert_eq!(normalize_slot_coord(&format!("30023:{pk}:article")), None);
        assert_eq!(normalize_slot_coord(&format!("1:{pk}:note")), None);
        assert_eq!(normalize_slot_coord("not-a-coord"), None);
        assert_eq!(normalize_slot_coord(&format!("30041:tooshort:d")), None);
    }

    #[test]
    fn test_compose_state_text_editing() {
        let mut compose = ComposeState::new();

        // Test character insertion
        compose.insert_char('H');
        compose.insert_char('e');
        compose.insert_char('l');
        compose.insert_char('l');
        compose.insert_char('o');
        assert_eq!(compose.title, "Hello");
        assert_eq!(compose.cursor_pos, 5);

        // Test cursor movement
        compose.cursor_left();
        assert_eq!(compose.cursor_pos, 4);
        compose.cursor_home();
        assert_eq!(compose.cursor_pos, 0);
        compose.cursor_end();
        assert_eq!(compose.cursor_pos, 5);

        // Test delete
        compose.delete_char();
        assert_eq!(compose.title, "Hell");
        assert_eq!(compose.cursor_pos, 4);
    }

    #[test]
    fn test_compose_state_field_navigation() {
        let mut compose = ComposeState::new();
        compose.title = "Test Title".to_string();

        // Start on title
        assert!(matches!(compose.focus, ComposeFocus::Title));

        // Tab without sections stays on title
        compose.next_field();
        assert!(matches!(compose.focus, ComposeFocus::Title));

        // Add a section
        compose.add_section();
        assert!(matches!(compose.focus, ComposeFocus::SectionTitle(0)));

        // Navigate to content
        compose.next_field();
        assert!(matches!(compose.focus, ComposeFocus::SectionContent(0)));

        // Tab cycles back to title
        compose.next_field();
        assert!(matches!(compose.focus, ComposeFocus::Title));

        // Back goes to last section content
        compose.prev_field();
        assert!(matches!(compose.focus, ComposeFocus::SectionContent(0)));
    }

    #[test]
    fn test_compose_state_tag_mode() {
        let mut compose = ComposeState::new();

        // Enter tag mode
        compose.enter_tag_mode();
        assert!(compose.tag_mode);
        assert!(matches!(compose.focus, ComposeFocus::TagName));

        // Type tag name
        compose.insert_char('t');
        compose.insert_char('a');
        compose.insert_char('g');
        compose.insert_char('s');
        assert_eq!(compose.current_tag_name, "tags");

        // Move to value
        compose.next_field();
        assert!(matches!(compose.focus, ComposeFocus::TagValue));

        // Type tag value
        compose.insert_char('r');
        compose.insert_char('u');
        compose.insert_char('s');
        compose.insert_char('t');
        assert_eq!(compose.current_tag_value, "rust");

        // Tab adds the tag and creates new tag entry
        compose.next_field();
        assert_eq!(compose.tags.len(), 1);
        assert_eq!(compose.tags[0].name, "tags");
        assert_eq!(compose.tags[0].value, "rust");

        // Exit tag mode (creates a section if none exist, then goes to it)
        compose.exit_tag_mode();
        assert!(!compose.tag_mode);
        assert_eq!(compose.sections.len(), 1); // Section was auto-created
        assert!(matches!(compose.focus, ComposeFocus::SectionTitle(0)));
    }

    #[test]
    fn test_compose_state_tags_to_nostr_format() {
        let tags = vec![
            // Add a "tags" entry (comma-separated) - expands to multiple t tags
            TagEntry {
                name: "tags".to_string(),
                value: "rust, nostr, programming".to_string(),
                ..Default::default()
            },
            // Add a simple single-value tag
            TagEntry {
                name: "author".to_string(),
                value: "testuser".to_string(),
                ..Default::default()
            },
            // Add a multi-value tag (comma-separated becomes single tag with multiple values)
            TagEntry {
                name: "relay".to_string(),
                value: "wss://relay1.com, wss://relay2.com".to_string(),
                ..Default::default()
            },
        ];

        let nostr_tags = ComposeState::tags_to_nostr_format(&tags);

        // "tags" should be expanded into multiple "t" tags
        assert_eq!(nostr_tags.len(), 5);
        assert_eq!(nostr_tags[0], vec!["t", "rust"]);
        assert_eq!(nostr_tags[1], vec!["t", "nostr"]);
        assert_eq!(nostr_tags[2], vec!["t", "programming"]);
        // Simple tag
        assert_eq!(nostr_tags[3], vec!["author", "testuser"]);
        // Multi-value tag becomes ["relay", "wss://relay1.com", "wss://relay2.com"]
        assert_eq!(nostr_tags[4], vec!["relay", "wss://relay1.com", "wss://relay2.com"]);
    }

    #[test]
    fn test_compose_state_sections() {
        let mut compose = ComposeState::new();

        // Add sections
        compose.add_section();
        assert_eq!(compose.sections.len(), 1);
        assert!(matches!(compose.focus, ComposeFocus::SectionTitle(0)));

        compose.add_section();
        assert_eq!(compose.sections.len(), 2);
        assert!(matches!(compose.focus, ComposeFocus::SectionTitle(1)));

        // Remove section
        compose.remove_section();
        assert_eq!(compose.sections.len(), 1);
    }

    #[test]
    fn test_compose_state_has_content() {
        let mut compose = ComposeState::new();

        // Empty state has no content (needs title AND sections for NKBIP-01)
        assert!(!compose.has_content());

        // Title alone is not enough
        compose.title = "Test".to_string();
        assert!(!compose.has_content());

        // Sections alone is not enough
        compose.title.clear();
        compose.sections.push(SectionCompose::default());
        assert!(!compose.has_content());

        // Both title and sections is valid content
        compose.title = "Test".to_string();
        assert!(compose.has_content());
    }

    #[test]
    fn test_compose_state_preview_json_publication() {
        // Preview shows current event based on focus
        let mut compose = ComposeState::new();
        compose.title = "Test Note".to_string();
        compose.sections.push(SectionCompose {
            title: "Section 1".to_string(),
            content: "Hello world".to_string(),
            ..Default::default()
        });

        // Default focus is Title, so should show 30040 publication event
        let json = compose.preview_event_json();
        let parsed: serde_json::Value = serde_json::from_str(&json).expect("Should be valid JSON");

        // Should be a single 30040 event (not an array)
        assert_eq!(parsed["kind"], 30040);
        assert_eq!(parsed["content"], ""); // MUST be empty
        assert!(parsed["tags"].as_array().unwrap().iter().any(|t| {
            t.as_array().map(|a| a[0] == "title" && a[1] == "Test Note").unwrap_or(false)
        }));
        // Should also carry an indexable `T` tag with the normalized slug
        assert!(parsed["tags"].as_array().unwrap().iter().any(|t| {
            t.as_array().map(|a| a[0] == "T" && a[1] == "test-note").unwrap_or(false)
        }));
        // Should have auto-update tag
        assert!(parsed["tags"].as_array().unwrap().iter().any(|t| {
            t.as_array().map(|a| a[0] == "auto-update").unwrap_or(false)
        }));
        // Should have `a` tag referencing the section
        assert!(parsed["tags"].as_array().unwrap().iter().any(|t| {
            t.as_array().map(|a| a[0] == "a").unwrap_or(false)
        }));
    }

    #[test]
    fn test_compose_state_preview_json_section() {
        let mut compose = ComposeState::new();
        compose.title = "My Publication".to_string();
        compose.sections.push(SectionCompose {
            title: "Chapter 1".to_string(),
            content: "First chapter content".to_string(),
            ..Default::default()
        });

        // Focus on section content
        compose.focus = ComposeFocus::SectionContent(0);
        let json = compose.preview_event_json();
        let parsed: serde_json::Value = serde_json::from_str(&json).expect("Should be valid JSON");

        // Should be a single 30041 section event
        assert_eq!(parsed["kind"], 30041);
        assert_eq!(parsed["content"], "First chapter content");

        // Should have an opaque nanoid d-tag (21 chars, URL-safe alphabet)
        let d_value = parsed["tags"]
            .as_array()
            .unwrap()
            .iter()
            .find_map(|t| {
                let a = t.as_array()?;
                if a.first()?.as_str()? == "d" {
                    Some(a.get(1)?.as_str()?.to_string())
                } else {
                    None
                }
            })
            .expect("section event should carry a d tag");
        assert_eq!(d_value.len(), 21, "nanoid d-tag should be 21 chars, got {:?}", d_value);
        assert!(
            d_value.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'),
            "d-tag should be URL-safe nanoid alphabet, got {:?}",
            d_value,
        );

        // Should have title tag
        assert!(parsed["tags"].as_array().unwrap().iter().any(|t| {
            t.as_array().map(|a| a[0] == "title" && a[1] == "Chapter 1").unwrap_or(false)
        }));
        // And an indexable `T` tag with the normalized slug
        assert!(parsed["tags"].as_array().unwrap().iter().any(|t| {
            t.as_array().map(|a| a[0] == "T" && a[1] == "chapter-1").unwrap_or(false)
        }));
    }

    #[test]
    fn test_d_tag_generation() {
        // Normal title
        assert_eq!(ComposeState::generate_d_tag("Hello World"), "hello-world");

        // Special characters
        assert_eq!(ComposeState::generate_d_tag("Aesop's Fables"), "aesop-s-fables");

        // Multiple spaces and special chars
        assert_eq!(ComposeState::generate_d_tag("The   Quick--Brown Fox!"), "the-quick-brown-fox");

        // Unicode (accented characters are kept since is_alphanumeric() returns true)
        assert_eq!(ComposeState::generate_d_tag("Café au Lait"), "café-au-lait");
    }

    #[test]
    fn test_author_n_tags() {
        // Simple author tag → one N twin, normalized like a d-tag
        let tags = vec![vec!["author".to_string(), "Aesop".to_string()]];
        assert_eq!(ComposeState::author_n_tags(&tags), vec![vec!["N".to_string(), "aesop".to_string()]]);

        // Multi-value author tag → one N per value; duplicates collapse
        let tags = vec![
            vec!["author".to_string(), "Jane Austen".to_string(), "AESOP".to_string()],
            vec!["author".to_string(), "Aesop".to_string()],
            vec!["t".to_string(), "fables".to_string()],
        ];
        assert_eq!(
            ComposeState::author_n_tags(&tags),
            vec![
                vec!["N".to_string(), "jane-austen".to_string()],
                vec!["N".to_string(), "aesop".to_string()],
            ]
        );

        // No author tag → no N tags
        assert!(ComposeState::author_n_tags(&[vec!["t".to_string(), "fables".to_string()]]).is_empty());
    }
    // --- ComposeBlockState tests ---

    #[test]
    fn test_compose_block_state_new() {
        let state = ComposeBlockState::new();
        assert!(state.blocks.is_empty());
        assert_eq!(state.block_cursor, 0);
        assert!(state.title.is_empty());
        assert!(!state.is_ready_to_publish());
    }

    #[test]
    fn test_compose_block_add_editable() {
        let mut state = ComposeBlockState::new();
        state.add_editable();
        assert_eq!(state.blocks.len(), 1);
        assert!(state.blocks[0].is_editable());
        assert_eq!(state.blocks[0].content(), "");
        assert_eq!(state.blocks[0].cursor(), Some(0));
        assert_eq!(state.block_cursor, 0);
    }

    #[test]
    fn test_compose_block_add_imported() {
        let mut state = ComposeBlockState::new();
        let addr = NAddr::new(30041, "author123", "section-1");
        state.add_imported(addr, "imported text".into(), "alice".into(), "Imported Section".into());
        assert_eq!(state.blocks.len(), 1);
        assert!(!state.blocks[0].is_editable());
        assert_eq!(state.blocks[0].content(), "imported text");
        assert_eq!(state.blocks[0].cursor(), None);
        assert_eq!(state.blocks[0].title, "Imported Section");
    }

    #[test]
    fn test_compose_block_toggle_fork_imported_to_forked() {
        let mut state = ComposeBlockState::new();
        let addr = NAddr::new(30041, "author123", "section-1");
        state.add_imported(addr, "original text".into(), "alice".into(), "Title".into());

        state.toggle_fork(0);
        assert!(state.blocks[0].is_editable());
        assert_eq!(state.blocks[0].content(), "original text");
        assert_eq!(state.blocks[0].cursor(), Some(0));
    }

    #[test]
    fn test_compose_block_toggle_fork_back() {
        let mut state = ComposeBlockState::new();
        let addr = NAddr::new(30041, "author123", "section-1");
        state.add_imported(addr, "original text".into(), "alice".into(), "Title".into());

        // Imported → Forked → Imported
        state.toggle_fork(0);
        assert!(state.blocks[0].is_editable());
        state.toggle_fork(0);
        assert!(!state.blocks[0].is_editable());
    }

    #[test]
    fn test_compose_block_move_up_down() {
        let mut state = ComposeBlockState::new();
        state.add_editable();
        state.blocks[0].title = "A".into();
        state.add_editable();
        state.blocks[1].title = "B".into();
        state.add_editable();
        state.blocks[2].title = "C".into();

        // Move B (idx 1) up → becomes idx 0
        state.block_cursor = 1;
        state.move_block_up(1);
        assert_eq!(state.blocks[0].title, "B");
        assert_eq!(state.blocks[1].title, "A");
        assert_eq!(state.block_cursor, 0);

        // Move B (idx 0) down → becomes idx 1
        state.move_block_down(0);
        assert_eq!(state.blocks[0].title, "A");
        assert_eq!(state.blocks[1].title, "B");
        assert_eq!(state.block_cursor, 1);
    }

    #[test]
    fn test_compose_block_remove_adjusts_cursor() {
        let mut state = ComposeBlockState::new();
        state.add_editable();
        state.add_editable();
        state.add_editable();
        state.block_cursor = 2;

        state.remove_block(2);
        assert_eq!(state.blocks.len(), 2);
        assert_eq!(state.block_cursor, 1); // Clamped to last
    }

    /// Block d-tags are opaque nanoids (21-char URL-safe), independent of
    /// titles, and stable across repeated calls — same rules as the
    /// ComposeState path.
    #[test]
    fn test_compose_block_d_tag_is_stable_nanoid() {
        let is_nanoid = |s: &str| {
            s.len() == 21
                && s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        };

        let mut state = ComposeBlockState::new();
        state.title = "My Article".into();
        state.add_editable();
        state.blocks[0].title = "Introduction".into();

        let pub_d = state.publication_d_tag();
        let block_d = state.block_d_tag(0);
        assert!(is_nanoid(&pub_d), "pub d-tag should be a nanoid: {pub_d:?}");
        assert!(is_nanoid(&block_d), "block d-tag should be a nanoid: {block_d:?}");
        assert_ne!(pub_d, block_d);

        // Stable: a second call returns the stored value, even after a rename.
        state.title = "Renamed".into();
        state.blocks[0].title = "Renamed Section".into();
        assert_eq!(state.publication_d_tag(), pub_d);
        assert_eq!(state.block_d_tag(0), block_d);
    }

    /// A forked block mints its own fresh nanoid — fork lineage is carried
    /// by the `fork`-marker `a` tag, never encoded into the d-tag.
    #[test]
    fn test_compose_block_d_tag_forked_is_fresh_nanoid() {
        let mut state = ComposeBlockState::new();
        state.title = "My Article".into();
        let addr = NAddr::new(30041, "author123", "original-section");
        state.add_imported(addr, "text".into(), "alice".into(), "Title".into());
        state.toggle_fork(0); // → Forked

        let d = state.block_d_tag(0);
        assert_eq!(d.len(), 21);
        assert!(!d.contains("original-section"));
        assert!(!d.contains("fork"));
    }

    #[test]
    fn test_compose_block_is_ready_to_publish() {
        let mut state = ComposeBlockState::new();
        assert!(!state.is_ready_to_publish());

        state.title = "Test".into();
        assert!(!state.is_ready_to_publish()); // No blocks

        state.add_editable();
        assert!(state.is_ready_to_publish()); // Title + block
    }
}
