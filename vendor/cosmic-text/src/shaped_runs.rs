// SPDX-License-Identifier: MIT OR Apache-2.0

//! cagents: the glyphs of runs shaped lately, for the next time the same text
//! is set in the same font.
//!
//! Words recur, in one text and in the next, and a run is shaped from its own
//! text alone, so its glyphs serve wherever it stands. They are kept as the
//! text and the font give them. What a line's spans add to them, such as a
//! color, each copy is given anew: see `Shaping::run`.

use alloc::boxed::Box;
#[cfg(not(feature = "std"))]
use alloc::vec::Vec;
use core::mem;
use core::ops::Range;

use crate::{AttrsOwned, HashMap, ShapeGlyph, Shaping};

/// What the glyphs of a run depend on besides its text and the known fonts.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Setting<'a> {
    /// Of these only the font they ask for and its features matter.
    pub(crate) attrs: &'a AttrsOwned,
    pub(crate) shaping: Shaping,
    pub(crate) rtl: bool,
}

impl Setting<'_> {
    fn same_glyphs(&self, attrs: &AttrsOwned, shaping: Shaping, rtl: bool) -> bool {
        self.attrs.compatible(attrs)
            && self.attrs.font_features == attrs.font_features
            && self.shaping == shaping
            && self.rtl == rtl
    }
}

/// The runs of one setting, and where their glyphs are.
#[derive(Debug)]
struct SettingRuns {
    attrs: AttrsOwned,
    shaping: Shaping,
    rtl: bool,
    runs: HashMap<Box<str>, Range<usize>>,
}

#[derive(Debug, Default)]
struct Generation {
    settings: Vec<SettingRuns>,
    /// The setting asked for last, mostly the one asked for next.
    last: usize,
    glyphs: Vec<ShapeGlyph>,
}

impl Generation {
    fn setting(&mut self, setting: &Setting) -> Option<&mut SettingRuns> {
        let same = |runs: &SettingRuns| setting.same_glyphs(&runs.attrs, runs.shaping, runs.rtl);
        if !self.settings.get(self.last).is_some_and(same) {
            self.last = self.settings.iter().position(same)?;
        }
        self.settings.get_mut(self.last)
    }

    fn find(&mut self, run: &str, setting: &Setting) -> Option<Range<usize>> {
        self.setting(setting)?.runs.get(run).cloned()
    }
}

/// The glyphs of runs shaped lately, at offsets from each run's start.
///
/// A run stays until as many glyphs as [`Self::GLYPHS`] have been added since
/// it was last asked for, and at most twice that.
#[derive(Debug, Default)]
pub(crate) struct ShapedRuns {
    recent: Generation,
    earlier: Generation,
}

impl ShapedRuns {
    /// The longest text kept, in bytes: longer ones seldom recur.
    const LONGEST: usize = 64;
    /// How many glyphs a generation holds, which take 1.5 MB.
    const GLYPHS: usize = 16 * 1024;

    pub(crate) fn get(&mut self, run: &str, setting: &Setting) -> Option<&[ShapeGlyph]> {
        if run.len() > Self::LONGEST {
            return None;
        }
        let at = match self.recent.find(run, setting) {
            Some(at) => at,
            None => {
                let at = self.earlier.find(run, setting)?;
                let glyphs = self.earlier.glyphs[at].to_vec();
                self.insert(run, setting, &glyphs)?
            }
        };
        Some(&self.recent.glyphs[at])
    }

    /// Keeps the glyphs of a run, and returns where, unless it is too long.
    pub(crate) fn insert(
        &mut self,
        run: &str,
        setting: &Setting,
        glyphs: &[ShapeGlyph],
    ) -> Option<Range<usize>> {
        if run.len() > Self::LONGEST {
            return None;
        }
        if self.recent.glyphs.len() + glyphs.len() > Self::GLYPHS {
            self.earlier = mem::take(&mut self.recent);
        }
        let start = self.recent.glyphs.len();
        self.recent.glyphs.extend_from_slice(glyphs);
        let at = start..self.recent.glyphs.len();
        if self.recent.setting(setting).is_none() {
            self.recent.settings.push(SettingRuns {
                attrs: setting.attrs.clone(),
                shaping: setting.shaping,
                rtl: setting.rtl,
                runs: HashMap::default(),
            });
        }
        self.recent
            .setting(setting)?
            .runs
            .insert(run.into(), at.clone());
        Some(at)
    }

    /// Forgets every run, as another font may now serve it.
    pub(crate) fn clear(&mut self) {
        *self = Self::default();
    }
}
