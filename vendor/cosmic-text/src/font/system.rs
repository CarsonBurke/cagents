use crate::shaped_runs::ShapedRuns;
use crate::{Attrs, Font, FontMatchAttrs, HashMap, ShapeBuffer};
use alloc::boxed::Box;
use alloc::collections::BTreeSet;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::fmt;
use core::ops::{Deref, DerefMut};
use fontdb::{FaceInfo, Query, Style};
use skrifa::raw::{ReadError, TableProvider as _};
use skrifa::MetadataProvider;

// re-export fontdb and harfrust
pub use fontdb;
pub use harfrust;

use super::fallback::{Fallback, Fallbacks, MonospaceFallbackInfo, PlatformFallback};

// The fields are used in the derived Ord implementation for sorting fallback candidates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct FontMatchKey {
    pub(crate) not_emoji: bool,
    pub(crate) font_weight_diff: u16,
    pub(crate) font_stretch_diff: u16,
    pub(crate) font_style_diff: u8,
    pub(crate) font_weight: u16,
    pub(crate) font_stretch: u16,
    pub(crate) id: fontdb::ID,
}

impl FontMatchKey {
    // Only what the face list already knows. Whether a face of another weight
    // is variable over the asked one needs its file, so it is asked for only
    // of the faces a fallback reaches: see `FontSystem::matches_weight`.
    fn new(attrs: &Attrs, face: &FaceInfo) -> FontMatchKey {
        // TODO: smarter way of detecting emoji
        let not_emoji = !face.post_script_name.contains("Emoji");
        let font_weight_diff = attrs.weight.0.abs_diff(face.weight.0);
        let font_weight = face.weight.0;
        let font_stretch_diff = attrs.stretch.to_number().abs_diff(face.stretch.to_number());
        let font_stretch = face.stretch.to_number();
        let font_style_diff = match (attrs.style, face.style) {
            (Style::Normal, Style::Normal)
            | (Style::Italic, Style::Italic)
            | (Style::Oblique, Style::Oblique) => 0,
            (Style::Italic, Style::Oblique) | (Style::Oblique, Style::Italic) => 1,
            (Style::Normal, Style::Italic)
            | (Style::Normal, Style::Oblique)
            | (Style::Italic, Style::Normal)
            | (Style::Oblique, Style::Normal) => 2,
        };
        let id = face.id;
        FontMatchKey {
            not_emoji,
            font_weight_diff,
            font_stretch_diff,
            font_style_diff,
            font_weight,
            font_stretch,
            id,
        }
    }
}

struct FontCachedCodepointSupportInfo {
    supported: Vec<u32>,
    not_supported: Vec<u32>,
}

impl FontCachedCodepointSupportInfo {
    const SUPPORTED_MAX_SZ: usize = 512;
    const NOT_SUPPORTED_MAX_SZ: usize = 1024;

    fn new() -> Self {
        Self {
            supported: Vec::with_capacity(Self::SUPPORTED_MAX_SZ),
            not_supported: Vec::with_capacity(Self::NOT_SUPPORTED_MAX_SZ),
        }
    }

    #[inline(always)]
    fn unknown_has_codepoint(
        &mut self,
        codepoint: u32,
        supported_insert_pos: usize,
        not_supported_insert_pos: usize,
        supports: impl FnOnce() -> bool,
    ) -> bool {
        let ret = supports();
        if ret {
            // don't bother inserting if we are going to truncate the entry away
            if supported_insert_pos != Self::SUPPORTED_MAX_SZ {
                self.supported.insert(supported_insert_pos, codepoint);
                self.supported.truncate(Self::SUPPORTED_MAX_SZ);
            }
        } else {
            // don't bother inserting if we are going to truncate the entry away
            if not_supported_insert_pos != Self::NOT_SUPPORTED_MAX_SZ {
                self.not_supported
                    .insert(not_supported_insert_pos, codepoint);
                self.not_supported.truncate(Self::NOT_SUPPORTED_MAX_SZ);
            }
        }
        ret
    }

    #[inline(always)]
    fn has_codepoint(&mut self, codepoint: u32, supports: impl FnOnce() -> bool) -> bool {
        match self.supported.binary_search(&codepoint) {
            Ok(_) => true,
            Err(supported_insert_pos) => match self.not_supported.binary_search(&codepoint) {
                Ok(_) => false,
                Err(not_supported_insert_pos) => self.unknown_has_codepoint(
                    codepoint,
                    supported_insert_pos,
                    not_supported_insert_pos,
                    supports,
                ),
            },
        }
    }
}

#[cfg(feature = "std")]
std::thread_local! {
    static CONTAINING: core::cell::Cell<u32> = const { core::cell::Cell::new(0) };
}

/// cagents: whether a panic on this thread now would be contained by
/// [`FontSystem`], for a panic hook that tells a crash from a glyph left out.
#[cfg(feature = "std")]
pub fn is_containing_panics() -> bool {
    CONTAINING.with(|depth| depth.get() > 0)
}

/// cagents: how much of the shaper a text may be given.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Trust {
    /// The shaping its line asks for.
    Full,
    /// One glyph per character, as the full shaping panicked on it.
    Plain,
    /// None, as that panicked too.
    None,
}

/// Access to the system fonts.
pub struct FontSystem {
    /// The locale of the system.
    locale: String,

    /// The underlying font database.
    db: fontdb::Database,

    /// Identity of the font database settings used by reusable line shaping.
    pub(crate) shape_revision: Arc<()>,

    /// Cache for loaded fonts from the database.
    font_cache: HashMap<(fontdb::ID, fontdb::Weight), Option<Arc<Font>>>,

    /// Sorted unique ID's of all Monospace fonts in DB
    monospace_font_ids: Vec<fontdb::ID>,

    /// Sorted unique ID's of all Monospace fonts in DB per script.
    /// A font may support multiple scripts of course, so the same ID
    /// may appear in multiple map value vecs.
    per_script_monospace_font_ids: HashMap<[u8; 4], Vec<fontdb::ID>>,

    /// Cache for font codepoint support info
    font_codepoint_support_info_cache: HashMap<fontdb::ID, FontCachedCodepointSupportInfo>,

    /// Cache for font matches.
    font_matches_cache: HashMap<FontMatchAttrs, Arc<Vec<FontMatchKey>>>,

    /// Each face's variable weight range, if it has one, read on first need.
    weight_axes: HashMap<fontdb::ID, Option<(f32, f32)>>,

    /// Scratch buffer for shaping and laying out.
    pub(crate) shape_buffer: ShapeBuffer,

    /// Buffer for use in `FontFallbackIter`.
    pub(crate) monospace_fallbacks_buffer: BTreeSet<MonospaceFallbackInfo>,

    /// Glyphs of the runs shaped lately.
    pub(crate) shaped_runs: ShapedRuns,

    /// List of fallbacks
    pub(crate) dyn_fallback: Box<dyn Fallback>,

    /// List of fallbacks
    pub(crate) fallbacks: Fallbacks,

    /// Texts that made shaping or layout panic, by hash, so that drawing one
    /// again does not panic again.
    distrusted: HashMap<u64, Trust>,

    /// Glyphs the rasterizer panicked on.
    #[cfg(feature = "swash")]
    pub(crate) unusable_glyphs: crate::HashSet<(fontdb::ID, u16)>,
}

impl fmt::Debug for FontSystem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FontSystem")
            .field("locale", &self.locale)
            .field("db", &self.db)
            .finish_non_exhaustive()
    }
}

impl FontSystem {
    const FONT_MATCHES_CACHE_SIZE_LIMIT: usize = 256;
    const DISTRUSTED_LIMIT: usize = 1024;
    /// Create a new [`FontSystem`], that allows access to any installed system fonts
    ///
    /// # Timing
    ///
    /// This function takes some time to run. On the release build, it can take up to a second,
    /// while debug builds can take up to ten times longer. For this reason, it should only be
    /// called once, and the resulting [`FontSystem`] should be shared.
    pub fn new() -> Self {
        Self::new_with_fonts(core::iter::empty())
    }

    /// Create a new [`FontSystem`] with a pre-specified set of fonts.
    pub fn new_with_fonts(fonts: impl IntoIterator<Item = fontdb::Source>) -> Self {
        Self::new_with_installed_fonts(Self::load_installed_fonts, fonts)
    }

    /// Create a new [`FontSystem`] with a pre-specified set of fonts and the installed ones,
    /// which `installed` puts into the database.
    pub fn new_with_installed_fonts(
        installed: impl FnOnce(&mut fontdb::Database),
        fonts: impl IntoIterator<Item = fontdb::Source>,
    ) -> Self {
        let locale = Self::get_locale();
        log::debug!("Locale: {locale}");

        let mut db = fontdb::Database::new();

        Self::load_fonts(&mut db, installed, fonts.into_iter());

        //TODO: configurable default fonts
        db.set_monospace_family("Noto Sans Mono");
        db.set_sans_serif_family("Open Sans");
        db.set_serif_family("DejaVu Serif");

        Self::new_with_locale_and_db_and_fallback(locale, db, PlatformFallback)
    }

    /// Create a new [`FontSystem`] with a pre-specified locale, font database and font fallback list.
    pub fn new_with_locale_and_db_and_fallback(
        locale: String,
        db: fontdb::Database,
        impl_fallback: impl Fallback + 'static,
    ) -> Self {
        let mut monospace_font_ids = db
            .faces()
            .filter(|face_info| {
                face_info.monospaced && !face_info.post_script_name.contains("Emoji")
            })
            .map(|face_info| face_info.id)
            .collect::<Vec<_>>();
        monospace_font_ids.sort();

        let mut per_script_monospace_font_ids: HashMap<[u8; 4], BTreeSet<fontdb::ID>> =
            HashMap::default();

        if cfg!(feature = "monospace_fallback") {
            for &id in &monospace_font_ids {
                db.with_face_data(id, |font_data, face_index| {
                    let face = skrifa::FontRef::from_index(font_data, face_index)?;
                    for script in face
                        .gpos()?
                        .script_list()?
                        .script_records()
                        .iter()
                        .chain(face.gsub()?.script_list()?.script_records().iter())
                    {
                        per_script_monospace_font_ids
                            .entry(script.script_tag().into_bytes())
                            .or_default()
                            .insert(id);
                    }
                    Ok::<_, ReadError>(())
                });
            }
        }

        let per_script_monospace_font_ids = per_script_monospace_font_ids
            .into_iter()
            .map(|(k, v)| (k, Vec::from_iter(v)))
            .collect();

        let fallbacks = Fallbacks::new(&impl_fallback, &[], &locale);

        Self {
            locale,
            db,
            shape_revision: Arc::new(()),
            monospace_font_ids,
            per_script_monospace_font_ids,
            font_cache: HashMap::default(),
            font_matches_cache: HashMap::default(),
            weight_axes: HashMap::default(),
            font_codepoint_support_info_cache: HashMap::default(),
            monospace_fallbacks_buffer: BTreeSet::default(),
            shaped_runs: ShapedRuns::default(),
            shape_buffer: ShapeBuffer::default(),
            dyn_fallback: Box::new(impl_fallback),
            fallbacks,
            distrusted: HashMap::default(),
            #[cfg(feature = "swash")]
            unusable_glyphs: crate::HashSet::default(),
        }
    }

    /// cagents: runs a step over text or fonts nobody has checked. If it
    /// panics, this returns `None`, with the scratch state the step may have
    /// left half-used renewed.
    #[cfg(feature = "std")]
    pub(crate) fn contain<R>(&mut self, step: impl FnOnce(&mut Self) -> R) -> Option<R> {
        CONTAINING.with(|depth| depth.set(depth.get() + 1));
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| step(&mut *self)));
        CONTAINING.with(|depth| depth.set(depth.get() - 1));
        match result {
            Ok(result) => Some(result),
            Err(_) => {
                log::error!("text shaping or rasterizing panicked");
                self.shape_buffer = ShapeBuffer::default();
                self.monospace_fallbacks_buffer.clear();
                // Iterating over fallbacks takes these for each step.
                self.fallbacks = Fallbacks::new(self.dyn_fallback.as_ref(), &[], &self.locale);
                None
            }
        }
    }

    /// Without the standard library a panic cannot be caught.
    #[cfg(not(feature = "std"))]
    pub(crate) fn contain<R>(&mut self, step: impl FnOnce(&mut Self) -> R) -> Option<R> {
        Some(step(self))
    }

    pub(crate) fn trust_in(&self, text: &str) -> Trust {
        if self.distrusted.is_empty() {
            return Trust::Full;
        }
        self.distrusted
            .get(&Self::text_hash(text))
            .copied()
            .unwrap_or(Trust::Full)
    }

    /// Lowers the trust in a text that made a step panic, and returns it.
    pub(crate) fn distrust(&mut self, text: &str) -> Trust {
        let trust = match self.trust_in(text) {
            Trust::Full if cfg!(feature = "swash") => Trust::Plain,
            _ => Trust::None,
        };
        if self.distrusted.len() >= Self::DISTRUSTED_LIMIT {
            self.distrusted.clear();
        }
        self.distrusted.insert(Self::text_hash(text), trust);
        trust
    }

    fn text_hash(text: &str) -> u64 {
        use core::hash::BuildHasher as _;
        crate::BuildHasher::default().hash_one(text)
    }

    /// Create a new [`FontSystem`] with a pre-specified locale and font database.
    pub fn new_with_locale_and_db(locale: String, db: fontdb::Database) -> Self {
        Self::new_with_locale_and_db_and_fallback(locale, db, PlatformFallback)
    }

    /// Get the locale.
    pub fn locale(&self) -> &str {
        &self.locale
    }

    /// Get the database.
    pub const fn db(&self) -> &fontdb::Database {
        &self.db
    }

    /// Get a mutable reference to the database.
    pub fn db_mut(&mut self) -> &mut fontdb::Database {
        self.shape_revision = Arc::new(());
        self.font_matches_cache.clear();
        self.weight_axes.clear();
        self.shaped_runs.clear();
        &mut self.db
    }

    /// Consume this [`FontSystem`] and return the locale and database.
    pub fn into_locale_and_db(self) -> (String, fontdb::Database) {
        (self.locale, self.db)
    }

    /// Get a font by its ID and weight.
    pub fn get_font(&mut self, id: fontdb::ID, weight: fontdb::Weight) -> Option<Arc<Font>> {
        self.font_cache
            .entry((id, weight))
            .or_insert_with(|| {
                #[cfg(feature = "std")]
                unsafe {
                    self.db.make_shared_face_data(id);
                }
                if let Some(font) = Font::new(&self.db, id, weight) {
                    Some(Arc::new(font))
                } else {
                    log::warn!(
                        "failed to load font '{}'",
                        self.db.face(id)?.post_script_name
                    );
                    None
                }
            })
            .clone()
    }

    pub fn is_monospace(&self, id: fontdb::ID) -> bool {
        self.monospace_font_ids.binary_search(&id).is_ok()
    }

    pub fn get_monospace_ids_for_scripts(
        &self,
        scripts: impl Iterator<Item = [u8; 4]>,
    ) -> Vec<fontdb::ID> {
        let mut ret = scripts
            .filter_map(|script| self.per_script_monospace_font_ids.get(&script))
            .flat_map(|ids| ids.iter().copied())
            .collect::<Vec<_>>();
        ret.sort();
        ret.dedup();
        ret
    }

    #[inline(always)]
    pub fn get_font_supported_codepoints_in_word(
        &mut self,
        id: fontdb::ID,
        weight: fontdb::Weight,
        word: &str,
    ) -> Option<usize> {
        let font = self.get_font(id, weight)?;
        #[cfg(feature = "monospace_fallback")]
        let code_points = font.unicode_codepoints();
        // The optional precomputed table is empty in the default build. Read
        // the loaded face's nominal cmap instead: treating that absent table
        // as no coverage makes even supported ASCII probe every mono fallback.
        #[cfg(not(feature = "monospace_fallback"))]
        let face = skrifa::FontRef::from_index(font.data(), self.db.face(id)?.index).ok()?;
        #[cfg(not(feature = "monospace_fallback"))]
        let charmap = face.charmap();
        let cache = self
            .font_codepoint_support_info_cache
            .entry(id)
            .or_insert_with(FontCachedCodepointSupportInfo::new);
        Some(
            word.chars()
                .filter(|ch| {
                    let codepoint = u32::from(*ch);
                    cache.has_codepoint(codepoint, || {
                        #[cfg(feature = "monospace_fallback")]
                        {
                            code_points.contains(&codepoint)
                        }
                        #[cfg(not(feature = "monospace_fallback"))]
                        {
                            charmap.map(codepoint).is_some()
                        }
                    })
                })
                .count(),
        )
    }

    pub fn get_font_matches(&mut self, attrs: &Attrs<'_>) -> Arc<Vec<FontMatchKey>> {
        // Clear the cache first if it reached the size limit
        if self.font_matches_cache.len() >= Self::FONT_MATCHES_CACHE_SIZE_LIMIT {
            log::trace!("clear font mache cache");
            self.font_matches_cache.clear();
        }

        self.font_matches_cache
            //TODO: do not create AttrsOwned unless entry does not already exist
            .entry(attrs.into())
            .or_insert_with(|| {
                #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
                let now = std::time::Instant::now();

                let mut font_match_keys = self
                    .db
                    .faces()
                    .map(|face| FontMatchKey::new(attrs, face))
                    .collect::<Vec<_>>();

                // Sort so we get the keys with weight_offset=0 first
                font_match_keys.sort();

                // db.query is better than above, but returns just one font
                let query = Query {
                    families: &[attrs.family],
                    weight: attrs.weight,
                    stretch: attrs.stretch,
                    style: attrs.style,
                };

                if let Some(id) = self.db.query(&query) {
                    if let Some(i) = font_match_keys
                        .iter()
                        .enumerate()
                        .find(|(_i, key)| key.id == id)
                        .map(|(i, _)| i)
                    {
                        // if exists move to front
                        let match_key = font_match_keys.remove(i);
                        font_match_keys.insert(0, match_key);
                    } else if let Some(face) = self.db.face(id) {
                        // else insert in front
                        let match_key = FontMatchKey::new(attrs, face);
                        font_match_keys.insert(0, match_key);
                    } else {
                        log::error!("Could not get face from db, that should've been there.");
                    }
                }

                #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
                {
                    let elapsed = now.elapsed();
                    log::debug!("font matches for {attrs:?} in {elapsed:?}");
                }

                Arc::new(font_match_keys)
            })
            .clone()
    }

    /// Whether a matched face draws at `weight`: it is that weight, or it is
    /// variable over a weight range that covers it.
    ///
    /// Telling a variable face apart needs its file. Upstream reads it for
    /// every known face of another weight each time a new family, weight,
    /// style or stretch is matched, which opens most of the system's font
    /// files for a first bold or italic span. Reading it here, once per face
    /// and only for the faces a fallback reaches, finds the same faces. A face
    /// whose file cannot be read counts as not variable until the database
    /// changes.
    pub(crate) fn matches_weight(&mut self, key: &FontMatchKey, weight: fontdb::Weight) -> bool {
        if key.font_weight_diff == 0 {
            return true;
        }
        let db = &self.db;
        let range = *self.weight_axes.entry(key.id).or_insert_with(|| {
            db.with_face_data(key.id, |font_data, face_index| {
                let font_ref = skrifa::FontRef::from_index(font_data, face_index).ok()?;
                let axis = font_ref.axes().get_by_tag(skrifa::Tag::new(b"wght"))?;
                Some((axis.min_value(), axis.max_value()))
            })
            .flatten()
        });
        range.is_some_and(|(min, max)| {
            let weight = f32::from(weight.0);
            weight >= min && weight <= max
        })
    }

    #[cfg(feature = "std")]
    fn get_locale() -> String {
        sys_locale::get_locale().unwrap_or_else(|| {
            log::warn!("failed to get system locale, falling back to en-US");
            String::from("en-US")
        })
    }

    #[cfg(not(feature = "std"))]
    fn get_locale() -> String {
        String::from("en-US")
    }

    #[cfg(feature = "std")]
    fn load_installed_fonts(db: &mut fontdb::Database) {
        db.load_system_fonts();
    }

    #[cfg(not(feature = "std"))]
    fn load_installed_fonts(_db: &mut fontdb::Database) {}

    #[cfg(feature = "std")]
    fn load_fonts(
        db: &mut fontdb::Database,
        installed: impl FnOnce(&mut fontdb::Database),
        fonts: impl Iterator<Item = fontdb::Source>,
    ) {
        #[cfg(not(target_arch = "wasm32"))]
        let now = std::time::Instant::now();

        installed(db);

        for source in fonts {
            db.load_font_source(source);
        }

        #[cfg(not(target_arch = "wasm32"))]
        log::debug!(
            "Parsed {} font faces in {}ms.",
            db.len(),
            now.elapsed().as_millis()
        );
    }

    #[cfg(not(feature = "std"))]
    fn load_fonts(
        db: &mut fontdb::Database,
        installed: impl FnOnce(&mut fontdb::Database),
        fonts: impl Iterator<Item = fontdb::Source>,
    ) {
        installed(db);

        for source in fonts {
            db.load_font_source(source);
        }
    }
}

/// A value borrowed together with an [`FontSystem`]
#[derive(Debug)]
pub struct BorrowedWithFontSystem<'a, T> {
    pub(crate) inner: &'a mut T,
    pub(crate) font_system: &'a mut FontSystem,
}

impl<T> Deref for BorrowedWithFontSystem<'_, T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        self.inner
    }
}

impl<T> DerefMut for BorrowedWithFontSystem<'_, T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.inner
    }
}

#[cfg(all(test, feature = "std", not(feature = "monospace_fallback")))]
#[path = "system/default_coverage_tests.rs"]
mod default_coverage_tests;

#[cfg(all(test, feature = "std"))]
#[path = "system/weight_match_tests.rs"]
mod weight_match_tests;

#[cfg(all(test, feature = "std"))]
#[path = "system/fallback_choice_tests.rs"]
mod fallback_choice_tests;
