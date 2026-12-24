use std::{
    borrow::Borrow,
    cell::Cell,
    error::Error,
    fmt::{Debug, Display, Write},
    hash::Hash,
    num::NonZeroU16,
    ops::{Deref, Shl},
    slice,
    str::FromStr,
};

use scoped_error::{expect_error, impl_context_error};

use super::{Bopomofo, BopomofoKind};

// Sound pairs fuzzy lookups take as one, for speakers who don't tell them
// apart; bits for set_fuzzy_sounds.
pub const FUZZY_Z_ZH: u32 = 1 << 0;
pub const FUZZY_C_CH: u32 = 1 << 1;
pub const FUZZY_S_SH: u32 = 1 << 2;
pub const FUZZY_N_L: u32 = 1 << 3;
pub const FUZZY_F_H: u32 = 1 << 4;
pub const FUZZY_R_L: u32 = 1 << 5;
/// ian/iang and uan/uang too.
pub const FUZZY_AN_ANG: u32 = 1 << 6;
pub const FUZZY_EN_ENG: u32 = 1 << 7;
pub const FUZZY_IN_ING: u32 = 1 << 8;
const FUZZY_INITIALS: u32 = (1 << 6) - 1;

thread_local! {
    // Per thread, where an editor does its lookups: a lookup takes no
    // options, and the IME has one setting for all its editors anyway.
    static FUZZY_SOUNDS: Cell<u32> = const { Cell::new(0) };
}

/// Sets the sound pairs [`Syllable::fuzzy_matches`] takes as one on this
/// thread, as bits like [`FUZZY_Z_ZH`].
pub fn set_fuzzy_sounds(sounds: u32) {
    FUZZY_SOUNDS.set(sounds);
}

/// The sound pairs set on this thread.
pub fn fuzzy_sounds() -> u32 {
    FUZZY_SOUNDS.get()
}

/// Whether a fuzzy match may have another initial than the query.
pub(crate) fn fuzzy_initials() -> bool {
    FUZZY_SOUNDS.get() & FUZZY_INITIALS != 0
}

#[derive(Default, Clone, Copy)]
pub struct SyllableVec {
    buf: [Syllable; Self::MAX_LEN],
    len: u8,
}

impl SyllableVec {
    pub const MAX_LEN: usize = 11;

    pub fn new() -> SyllableVec {
        Self::default()
    }

    pub fn push(&mut self, value: Syllable) {
        if self.len == Self::MAX_LEN as u8 {
            panic!("SyllableVec can only store up to 10 syllables");
        }
        self.buf[self.len as usize] = value;
        self.len += 1;
    }
}

impl Eq for SyllableVec {}

impl PartialEq for SyllableVec {
    fn eq(&self, other: &Self) -> bool {
        self.as_ref().eq(other.as_ref())
    }
}

impl PartialOrd for SyllableVec {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        self.as_ref().partial_cmp(other.as_ref())
    }
}

impl Ord for SyllableVec {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.as_ref().cmp(other.as_ref())
    }
}

impl Hash for SyllableVec {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.as_ref().hash(state);
    }
}

impl Debug for SyllableVec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SyllableVec")
            .field("buf", &self.as_ref())
            .field("len", &self.len)
            .finish()
    }
}

impl Borrow<[Syllable]> for SyllableVec {
    fn borrow(&self) -> &[Syllable] {
        &self.buf[..(self.len as usize)]
    }
}

impl Deref for SyllableVec {
    type Target = [Syllable];

    fn deref(&self) -> &Self::Target {
        &self.buf[..(self.len as usize)]
    }
}

impl<'a> IntoIterator for &'a SyllableVec {
    type Item = &'a Syllable;
    type IntoIter = slice::Iter<'a, Syllable>;

    fn into_iter(self) -> Self::IntoIter {
        self.buf[..(self.len as usize)].into_iter()
    }
}

impl<T> From<T> for SyllableVec
where
    T: AsRef<[Syllable]>,
{
    fn from(value: T) -> Self {
        if value.as_ref().len() > Self::MAX_LEN {
            panic!("SyllableVec can only store up to 10 syllables");
        }
        let mut vec = SyllableVec::new();
        let len = value.as_ref().len().min(Self::MAX_LEN);
        vec.buf[..len].copy_from_slice(&value.as_ref()[..len]);
        vec.len = len as u8;
        vec
    }
}

impl FromStr for SyllableVec {
    type Err = ParseSyllableError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        expect_error("Failed to parse bopomofo to syllables from string", || {
            let mut res = SyllableVec::new();
            let mut builder = SyllableBuilder::new();
            for ch in s.chars() {
                if ch.is_whitespace() || ch == '-' {
                    res.push(builder.build());
                    builder = SyllableBuilder::new();
                    continue;
                }
                let bopomofo: Bopomofo = Bopomofo::try_from(ch)?;
                builder = builder.insert(bopomofo)?;
            }
            res.push(builder.build());
            Ok(res)
        })
    }
}

/// The consonants and vowels that are taken together to make a single sound.
///
/// <https://en.m.wikipedia.org/wiki/Syllable#Chinese_model>
#[derive(Clone, Copy, PartialEq, Eq, Ord, PartialOrd, Hash)]
#[repr(transparent)]
pub struct Syllable {
    value: NonZeroU16,
}

impl Debug for Syllable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if f.alternate() {
            f.debug_struct("Syllable")
                .field("value", &self.value)
                .field("to_string()", &self.to_string())
                .finish()
        } else {
            f.write_str(&self.to_string())
        }
    }
}

#[allow(clippy::unusual_byte_groupings)]
impl Syllable {
    const EMPTY_PATTERN: u16 = 0b1000000_00_0000_000;
    const EMPTY: Syllable = Syllable {
        value: match NonZeroU16::new(Self::EMPTY_PATTERN) {
            Some(v) => v,
            None => unreachable!(),
        },
    };
    /// Creates a new empty syllable.
    pub const fn new() -> Syllable {
        Syllable::EMPTY
    }
    /// Creates a new syllable builder.
    pub const fn builder() -> SyllableBuilder {
        SyllableBuilder::new()
    }
    /// Returns the initial part of the syllable.
    pub const fn initial(&self) -> Option<Bopomofo> {
        let index = (self.value.get() & 0b0111111_00_0000_000) >> 9;
        if index == 0 {
            None
        } else {
            Bopomofo::from_initial(index - 1)
        }
    }
    /// Returns the medial part of the syllable.
    pub const fn medial(&self) -> Option<Bopomofo> {
        let index = (self.value.get() & 0b0000000_11_0000_000) >> 7;
        if index == 0 {
            None
        } else {
            Bopomofo::from_medial(index - 1)
        }
    }
    /// Returns the rime part of the syllable.
    pub const fn rime(&self) -> Option<Bopomofo> {
        let index = (self.value.get() & 0b0000000_00_1111_000) >> 3;
        if index == 0 {
            None
        } else {
            Bopomofo::from_rime(index - 1)
        }
    }
    /// Returns the tone of the syllable.
    pub const fn tone(&self) -> Option<Bopomofo> {
        let index = self.value.get() & 0b0000000_00_0000_111;
        if index == 0 {
            None
        } else {
            Bopomofo::from_tone(index - 1)
        }
    }
    /// Removes the initial from the syllable.
    pub fn remove_initial(&mut self) -> Option<Bopomofo> {
        let ret = self.initial();
        let value = self.value.get() & 0b0000000_11_1111_111;
        self.value = match value {
            0 => Syllable::EMPTY.value,
            _ => NonZeroU16::new(value).unwrap(),
        };
        ret
    }
    /// Removes the medial from the syllable.
    pub fn remove_medial(&mut self) -> Option<Bopomofo> {
        let ret = self.medial();
        let value = self.value.get() & 0b1111111_00_1111_111;
        self.value = match value {
            0 => Syllable::EMPTY.value,
            _ => NonZeroU16::new(value).unwrap(),
        };
        ret
    }
    /// Removes the rime from the syllable.
    pub fn remove_rime(&mut self) -> Option<Bopomofo> {
        let ret = self.rime();
        let value = self.value.get() & 0b1111111_11_0000_111;
        self.value = match value {
            0 => Syllable::EMPTY.value,
            _ => NonZeroU16::new(value).unwrap(),
        };
        ret
    }
    /// Removes the tone from the syllable.
    pub fn remove_tone(&mut self) -> Option<Bopomofo> {
        let ret = self.tone();
        let value = self.value.get() & 0b1111111_11_1111_000;
        self.value = match value {
            0 => Syllable::EMPTY.value,
            _ => NonZeroU16::new(value).unwrap(),
        };
        ret
    }
    /// Returns whether the syllable is empty.
    pub const fn is_empty(&self) -> bool {
        self.value.get() == Syllable::EMPTY.value.get()
    }
    /// Returns whether the syllable has an initial.
    pub fn has_initial(&self) -> bool {
        self.initial().is_some()
    }
    /// Returns whether the syllable has a medial
    pub fn has_medial(&self) -> bool {
        self.medial().is_some()
    }
    /// Returns whether the syllable has a rime.
    pub fn has_rime(&self) -> bool {
        self.rime().is_some()
    }
    /// Returns whether the syllable has a tone.
    pub fn has_tone(&self) -> bool {
        self.tone().is_some()
    }
    /// Returns whether the syllable partially matches another syllable.
    pub fn starts_with(&self, other: Syllable) -> bool {
        let trailing_zeros = other.to_u16().trailing_zeros();
        let mask = if trailing_zeros >= 9 {
            9
        } else if trailing_zeros >= 7 {
            7
        } else if trailing_zeros >= 3 {
            3
        } else {
            0
        };
        let self_prefix = self.to_u16() >> mask;
        let other_prefix = other.to_u16() >> mask;
        self_prefix == other_prefix
    }
    /// Tone bits no tone uses. They mark a pinyin abbreviation, which is
    /// otherwise the same syllable as a whole one: sh and shi are both ㄕ.
    const ABBREVIATION: u16 = 0b111;
    /// Marks the syllable as a pinyin abbreviation: it stands for any
    /// syllable it starts, as zh does in zhg (這個).
    pub fn abbreviate(self) -> Syllable {
        Syllable {
            value: self.value | Self::ABBREVIATION,
        }
    }
    /// Returns whether the syllable is a pinyin abbreviation.
    pub fn is_abbreviation(&self) -> bool {
        self.value.get() & 0b111 == Self::ABBREVIATION
    }
    /// Returns whether the syllable is one that the typed `query` can mean
    /// in [`FuzzyPartialPrefix`](crate::dictionary::LookupStrategy) lookups:
    /// itself when the query has a tone, any of its tones when not, and any
    /// syllable starting with an abbreviation. Pinyin y stands for ㄩ too
    /// (yu, yuan), which the ㄧ it is kept as doesn't start. Sounds set
    /// with [`set_fuzzy_sounds`] count as the same.
    pub fn fuzzy_matches(&self, query: Syllable) -> bool {
        let sounds = FUZZY_SOUNDS.get();
        let this = self.merge_fuzzy_sounds(sounds);
        let query = query.merge_fuzzy_sounds(sounds);
        if query.is_abbreviation() {
            let mut query = query;
            query.remove_tone();
            this.starts_with(query)
                || query.initial().is_none()
                    && query.medial() == Some(Bopomofo::I)
                    && this.initial().is_none()
                    && this.medial() == Some(Bopomofo::IU)
        } else if query.has_tone() {
            this == query
        } else {
            this.to_u16() >> 3 == query.to_u16() >> 3
        }
    }
    /// The syllable with each sound of a pair in `sounds` spelled as the
    /// pair's other one, so both spellings compare equal: with z/zh, ㄓㄨㄥ
    /// becomes ㄗㄨㄥ.
    // ponytail: pairs are swapped in zhuyin, so r/l takes ㄖ (ri) for ㄌ
    // rather than ㄌㄧ (li); spell ri out if someone misses it.
    fn merge_fuzzy_sounds(mut self, sounds: u32) -> Syllable {
        use Bopomofo::*;
        if sounds == 0 {
            return self;
        }
        let on = |pair| sounds & pair != 0;
        let initial = match self.initial() {
            Some(ZH) if on(FUZZY_Z_ZH) => Some(Z),
            Some(CH) if on(FUZZY_C_CH) => Some(C),
            Some(SH) if on(FUZZY_S_SH) => Some(S),
            // With n/l as well, r, l and n are all one.
            Some(R) if on(FUZZY_R_L) => Some(if on(FUZZY_N_L) { N } else { L }),
            Some(L) if on(FUZZY_N_L) => Some(N),
            Some(H) if on(FUZZY_F_H) => Some(F),
            _ => None,
        };
        if let Some(initial) = initial {
            self.update(initial);
        }
        let rime = match (self.medial(), self.rime()) {
            (_, Some(ANG)) if on(FUZZY_AN_ANG) => Some(AN),
            (Some(I), Some(ENG)) if on(FUZZY_IN_ING) => Some(EN),
            // Pinyin en and eng, and wen and weng; ㄨㄣ and ㄨㄥ after an
            // initial are un and ong, which don't sound alike.
            (None, Some(ENG)) if on(FUZZY_EN_ENG) => Some(EN),
            (Some(U), Some(ENG)) if on(FUZZY_EN_ENG) && !self.has_initial() => Some(EN),
            _ => None,
        };
        if let Some(rime) = rime {
            self.update(rime);
        }
        self
    }
    /// Returns the `Syllable` encoded in a u16 integer.
    ///
    /// There are 21 initials, 3 medial, 13 rimes, 5 tones.
    ///
    /// The data layout used:
    ///
    /// ```text
    ///  0                   1
    ///  0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5
    /// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
    /// |   Initial   | M | Rime  |Tone |
    /// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
    /// ```
    pub fn to_u16(self) -> u16 {
        self.value.get()
    }
    /// Combines the current syllable with a new sound.
    pub fn update(&mut self, bopomofo: Bopomofo) {
        let orig = self.value.get();
        let value = match bopomofo.kind() {
            BopomofoKind::Initial => (orig & 0b0000000_11_1111_111) | bopomofo.index().shl(9),
            BopomofoKind::Medial => (orig & 0b0111111_00_1111_111) | bopomofo.index().shl(7),
            BopomofoKind::Rime => (orig & 0b0111111_11_0000_111) | bopomofo.index().shl(3),
            BopomofoKind::Tone => (orig & 0b0111111_11_1111_000) | bopomofo.index(),
        };
        self.value = NonZeroU16::new(value).unwrap();
    }
    /// Removes components of the syllable.
    pub fn pop(&mut self) -> Option<Bopomofo> {
        if self.has_tone() {
            return self.remove_tone();
        }
        if self.has_rime() {
            return self.remove_rime();
        }
        if self.has_medial() {
            return self.remove_medial();
        }
        if self.has_initial() {
            return self.remove_initial();
        }
        None
    }
    /// Resets the syllable to empty.
    pub fn clear(&mut self) {
        *self = Syllable::EMPTY
    }
}

impl Default for Syllable {
    fn default() -> Self {
        Syllable::new()
    }
}

impl From<Syllable> for u16 {
    fn from(syl: Syllable) -> Self {
        syl.to_u16()
    }
}

impl From<&Syllable> for u16 {
    fn from(syl: &Syllable) -> Self {
        syl.to_u16()
    }
}

impl TryFrom<u16> for Syllable {
    type Error = DecodeSyllableError;

    fn try_from(value: u16) -> Result<Self, Self::Error> {
        // TODO check invalid value
        expect_error("Failed to decode a Syllable from u16", || {
            Ok(Syllable {
                value: NonZeroU16::try_from(value)?,
            })
        })
    }
}

impl FromStr for Syllable {
    type Err = ParseSyllableError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        expect_error("Failed to parse bopomofo to syllables from string", || {
            let mut builder = Syllable::builder();
            for c in s.chars() {
                let bopomofo = Bopomofo::try_from(c)?;
                builder = builder.insert(bopomofo)?;
            }
            Ok(builder.build())
        })
    }
}

impl AsRef<Syllable> for Syllable {
    fn as_ref(&self) -> &Syllable {
        self
    }
}

impl Display for Syllable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for &bopomofo in [&self.initial(), &self.medial(), &self.rime(), &self.tone()] {
            if let Some(bopomofo) = bopomofo {
                f.write_char(bopomofo.into())?;
            }
        }
        Ok(())
    }
}

/// A syllable builder can be used to construct syllables at compile time.
#[derive(Debug)]
pub struct SyllableBuilder {
    value: u16,
    step: u8,
}

impl Default for SyllableBuilder {
    fn default() -> SyllableBuilder {
        SyllableBuilder::new()
    }
}

impl SyllableBuilder {
    /// Creates a new syllable builder.
    pub const fn new() -> SyllableBuilder {
        SyllableBuilder {
            value: Syllable::EMPTY_PATTERN,
            step: 0,
        }
    }
    /// Inserts syllable components and checks they follow correct order.
    #[allow(clippy::unusual_byte_groupings)]
    pub const fn insert(
        mut self,
        bopomofo: Bopomofo,
    ) -> Result<SyllableBuilder, BuildSyllableError> {
        match bopomofo.kind() {
            BopomofoKind::Initial => {
                if self.value & 0b0111111_00_0000_000 != 0 {
                    return Err(BuildSyllableError::multiple_initials());
                }
                if self.step > 0 {
                    return Err(BuildSyllableError::incorrect_order());
                }
                self.step = 1;
                self.value &= 0b0000000_11_1111_111;
                self.value |= (bopomofo as u16 + 1) << 9;
            }
            BopomofoKind::Medial => {
                if self.value & 0b0000000_11_0000_000 != 0 {
                    return Err(BuildSyllableError::multiple_medials());
                }
                if self.step > 1 {
                    return Err(BuildSyllableError::incorrect_order());
                }
                self.step = 2;
                self.value &= 0b0111111_00_1111_111;
                self.value |= (bopomofo as u16 - 20) << 7;
            }
            BopomofoKind::Rime => {
                if self.value & 0b0000000_00_1111_000 != 0 {
                    return Err(BuildSyllableError::multiple_rimes());
                }
                if self.step > 2 {
                    return Err(BuildSyllableError::incorrect_order());
                }
                self.step = 3;
                self.value &= 0b0111111_11_0000_111;
                self.value |= (bopomofo as u16 - 23) << 3;
            }
            BopomofoKind::Tone => {
                if self.value & 0b0000000_00_0000_111 != 0 {
                    return Err(BuildSyllableError::multiple_tones());
                }
                if self.step > 3 {
                    return Err(BuildSyllableError::incorrect_order());
                }
                self.step = 4;
                self.value &= 0b0111111_11_1111_000;
                self.value |= bopomofo as u16 - 36;
            }
        };
        Ok(self)
    }
    /// Builds the syllable.
    pub const fn build(self) -> Syllable {
        Syllable {
            value: match NonZeroU16::new(self.value) {
                Some(v) => v,
                None => unreachable!(),
            },
        }
    }
}

impl_context_error!(pub DecodeSyllableError);

/// Errors when parsing a str to a syllable.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SyllableErrorKind {
    MultipleInitials,
    MultipleMedials,
    MultipleRimes,
    MultipleTones,
    IncorrectOrder,
    InvalidBopomofo,
}

/// Errors when building a new syllable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuildSyllableError {
    kind: SyllableErrorKind,
}

impl BuildSyllableError {
    const fn multiple_initials() -> BuildSyllableError {
        Self {
            kind: SyllableErrorKind::MultipleInitials,
        }
    }
    const fn multiple_medials() -> BuildSyllableError {
        Self {
            kind: SyllableErrorKind::MultipleMedials,
        }
    }
    const fn multiple_rimes() -> BuildSyllableError {
        Self {
            kind: SyllableErrorKind::MultipleRimes,
        }
    }
    const fn multiple_tones() -> BuildSyllableError {
        Self {
            kind: SyllableErrorKind::MultipleTones,
        }
    }
    const fn incorrect_order() -> BuildSyllableError {
        Self {
            kind: SyllableErrorKind::IncorrectOrder,
        }
    }
    pub fn kind(&self) -> &SyllableErrorKind {
        &self.kind
    }
}

impl Display for BuildSyllableError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Syllable build error: {:?}", self.kind)
    }
}

impl Error for BuildSyllableError {}

impl_context_error!(pub ParseSyllableError);

/// Builds a syllable from bopomofos.
///
/// `syl!` can be used in const context. It is meant for
/// embedding const syllables or writing tests.
///
/// # Examples
///
/// Build a syllable
/// ```
/// use chewing::zhuyin::Bopomofo::{K, U, TONE4};
/// use chewing::syl;
///
/// let syl = syl![K, U, TONE4];
///
/// assert_eq!("ㄎㄨˋ", syl.to_string());
/// ```
///
/// # Panics
///
/// `syl!` can panic if the bopomofos are not well formed.
/// For example, multiple initials or incorrect orders both cause
/// the macro to panic.
#[macro_export]
macro_rules! syl {
    () => { $crate::zhuyin::Syllable::new() };
    ($($bopomofo:expr),+) => {
        {
            let mut builder = $crate::zhuyin::Syllable::builder();
            $(builder = match builder.insert($bopomofo) {
                Ok(b) => b,
                Err(_) => panic!("unable to build syllable"),
            };)+
            builder.build()
        }
    };
}

#[cfg(test)]
mod test {
    use super::{Bopomofo, Syllable, SyllableVec};

    #[test]
    fn syllable_vec_size() {
        assert_eq!(size_of::<SyllableVec>(), 24);
    }

    #[test]
    fn syllable_hsu_sdf_as_u16() {
        let syl = Syllable::builder().insert(Bopomofo::S).unwrap().build();
        assert_eq!(0x2A00, syl.to_u16());

        let syl = Syllable::builder().insert(Bopomofo::D).unwrap().build();
        assert_eq!(0xA00, syl.to_u16());

        let syl = Syllable::builder().insert(Bopomofo::F).unwrap().build();
        assert_eq!(0x800, syl.to_u16());
    }

    #[test]
    fn syllable_update_as_u16() {
        let mut syl = Syllable::new();
        syl.update(Bopomofo::I);
        assert_eq!(128, syl.to_u16());

        syl.update(Bopomofo::TONE2);
        assert_eq!(130, syl.to_u16());

        syl.update(Bopomofo::X);
        assert_eq!(7298, syl.to_u16());
    }

    #[test]
    fn empty_syllable_as_u16() {
        Syllable::builder().build().to_u16();
    }

    #[test]
    fn syllable_as_u16_roundtrip() {
        let syl = Syllable::builder().insert(Bopomofo::S).unwrap().build();
        assert_eq!(syl, syl.to_u16().try_into().unwrap());
    }

    #[test]
    fn syllable_starts_with() {
        assert!(
            syl![Bopomofo::X, Bopomofo::I, Bopomofo::EN, Bopomofo::TONE4].starts_with(syl![
                Bopomofo::X,
                Bopomofo::I,
                Bopomofo::EN
            ])
        );
        assert!(
            syl![Bopomofo::X, Bopomofo::I, Bopomofo::EN, Bopomofo::TONE4]
                .starts_with(syl![Bopomofo::X, Bopomofo::I])
        );
        assert!(
            syl![Bopomofo::X, Bopomofo::I, Bopomofo::EN, Bopomofo::TONE4]
                .starts_with(syl![Bopomofo::X])
        );
        assert!(
            !syl![Bopomofo::X, Bopomofo::I, Bopomofo::EN, Bopomofo::TONE4]
                .starts_with(syl![Bopomofo::Q])
        );
    }

    #[test]
    fn fuzzy_matches_tells_whole_syllables_from_abbreviations() {
        use Bopomofo::*;
        // Pinyin yi is ㄧ, a whole syllable: not ㄧㄡ (又).
        assert!(syl![I, TONE1].fuzzy_matches(syl![I]));
        assert!(!syl![I, OU, TONE4].fuzzy_matches(syl![I]));
        // An abbreviation stands for any syllable it starts, and sh is ㄕ
        // like shi.
        assert!(syl![SH, U, TONE1].fuzzy_matches(syl![SH].abbreviate()));
        assert!(!syl![SH, U, TONE1].fuzzy_matches(syl![SH]));
        // y is kept as ㄧ, but yu, yuan and yun start with ㄩ.
        assert!(syl![I, EN, TONE2].fuzzy_matches(syl![I].abbreviate()));
        assert!(syl![IU, AN, TONE2].fuzzy_matches(syl![I].abbreviate()));
        assert!(!syl![U, O, TONE3].fuzzy_matches(syl![I].abbreviate()));
        assert!(!syl![J, IU, TONE3].fuzzy_matches(syl![I].abbreviate()));
        // A tone narrows it to one syllable.
        assert!(syl![M, A, TONE3].fuzzy_matches(syl![M, A, TONE3]));
        assert!(!syl![M, A, TONE4].fuzzy_matches(syl![M, A, TONE3]));
        // The mark shows as no tone.
        assert_eq!(syl![ZH].abbreviate().to_string(), "ㄓ");
    }

    #[test]
    fn fuzzy_sounds_match_either_of_a_pair() {
        use super::*;
        use Bopomofo::*;
        // 中 typed zong, or 宗 typed zhong: only with z/zh.
        assert!(!syl![ZH, U, ENG, TONE1].fuzzy_matches(syl![Z, U, ENG]));
        set_fuzzy_sounds(FUZZY_Z_ZH | FUZZY_IN_ING | FUZZY_R_L | FUZZY_N_L);
        assert!(syl![ZH, U, ENG, TONE1].fuzzy_matches(syl![Z, U, ENG]));
        assert!(syl![Z, U, ENG, TONE1].fuzzy_matches(syl![ZH, U, ENG, TONE1]));
        assert!(syl![ZH, U, ENG, TONE1].fuzzy_matches(syl![Z].abbreviate()));
        assert!(!syl![CH, U, ENG, TONE2].fuzzy_matches(syl![C, U, ENG]));
        // 應 typed yin; ㄥ after no medial is en/eng, not on here.
        assert!(syl![I, ENG, TONE1].fuzzy_matches(syl![I, EN]));
        assert!(!syl![F, ENG, TONE1].fuzzy_matches(syl![F, EN]));
        // r/l with n/l: 然 typed nan.
        assert!(syl![R, AN, TONE2].fuzzy_matches(syl![N, AN]));
        assert!(fuzzy_initials());
        set_fuzzy_sounds(FUZZY_EN_ENG | FUZZY_AN_ANG);
        assert!(!fuzzy_initials());
        // 翁 typed wen, 江 typed jian; 東 isn't dun.
        assert!(syl![U, ENG, TONE1].fuzzy_matches(syl![U, EN]));
        assert!(syl![J, I, ANG, TONE1].fuzzy_matches(syl![J, I, AN]));
        assert!(!syl![D, U, ENG, TONE1].fuzzy_matches(syl![D, U, EN]));
    }

    #[test]
    fn syl_macro_rules() {
        let syl = syl![];
        assert_eq!(Syllable::new(), syl);

        let syl = syl![Bopomofo::S];
        assert_eq!(
            Syllable::builder().insert(Bopomofo::S).unwrap().build(),
            syl
        );

        let syl = syl![Bopomofo::S, Bopomofo::I, Bopomofo::EN, Bopomofo::TONE4];
        assert_eq!(
            Syllable::builder()
                .insert(Bopomofo::S)
                .unwrap()
                .insert(Bopomofo::I)
                .unwrap()
                .insert(Bopomofo::EN)
                .unwrap()
                .insert(Bopomofo::TONE4)
                .unwrap()
                .build(),
            syl
        );
    }

    #[test]
    #[should_panic]
    fn syl_macro_rules_fool_proof() {
        syl![Bopomofo::S, Bopomofo::D];
    }

    #[test]
    fn syl_macro_rules_comiles_in_const() {
        const SYLLABLE: Syllable = syl![Bopomofo::S, Bopomofo::I, Bopomofo::EN];
        assert_eq!(
            Syllable::builder()
                .insert(Bopomofo::S)
                .unwrap()
                .insert(Bopomofo::I)
                .unwrap()
                .insert(Bopomofo::EN)
                .unwrap()
                .build(),
            SYLLABLE
        );
    }

    #[test]
    fn new_and_pop_bopomofo() {
        let mut syl = syl![Bopomofo::S, Bopomofo::I, Bopomofo::EN, Bopomofo::TONE4];
        assert_eq!(Some(Bopomofo::TONE4), syl.pop());
        assert_eq!(Some(Bopomofo::EN), syl.pop());
        assert_eq!(Some(Bopomofo::I), syl.pop());
        assert_eq!(Some(Bopomofo::S), syl.pop());
        assert_eq!(None, syl.pop());
        assert_eq!(syl![], syl);
    }
}
