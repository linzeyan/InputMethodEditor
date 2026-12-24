//! Abstract input method editors.

use std::{
    any::Any,
    cmp::{max, min},
    fmt::Debug,
    fs::{self, File},
    hash::{DefaultHasher, Hash, Hasher},
    io::Write,
    mem,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError, Weak},
};

use bstr::ByteSlice;
use log::{debug, error, info, warn};
use scoped_error::{ErrorExt, bail, expect_error, impl_context_error};

pub use self::{abbrev::AbbrevTable, selection::symbol::SymbolSelector};
use self::{
    composition_editor::CompositionEditor,
    selection::{phrase::PhraseSelector, symbol::SpecialSymbolSelector},
    zhuyin_layout::{KeyBehavior, Standard, SyllableEditor},
};
use crate::{
    conversion::{
        ChewingEngine, ConversionEngine, Decoder, Interval, LatticeBuilder, Outcome, Selection,
        SimpleEngine, Symbol, full_width_symbol_input, special_symbol_input,
    },
    dictionary::{CompositeDict, LookupStrategy, StringTable},
    input::{KeyState, KeyboardEvent, keysym::*},
    lm::{LoadMode, StaticDict, StaticLm},
    path::SearchPath,
    user::{HistoryDict, UserDict, migrate_v3_to_v4, should_migrate_from_v3},
    zhuyin::{Syllable, SyllableVec},
};

mod abbrev;
mod composition_editor;
mod selection;
pub mod zhuyin_layout;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LanguageMode {
    Chinese,
    English,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CharacterForm {
    Halfwidth,
    Fullwidth,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserPhraseAddDirection {
    Forward,
    Backward,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConversionEngineKind {
    SimpleEngine,
    ChewingEngine,
    FuzzyChewingEngine,
}

#[derive(Debug, Clone, Copy)]
pub struct EditorOptions {
    pub easy_symbol_input: bool,
    pub esc_clear_all_buffer: bool,
    pub space_is_select_key: bool,
    pub auto_shift_cursor: bool,
    pub phrase_choice_rearward: bool,
    pub disable_auto_learn_phrase: bool,
    pub auto_commit_threshold: usize,
    pub candidates_per_page: usize,
    pub language_mode: LanguageMode,
    pub character_form: CharacterForm,
    pub user_phrase_add_dir: UserPhraseAddDirection,
    pub conversion_engine: ConversionEngineKind,
    pub enable_fullwidth_toggle_key: bool,
    pub sort_candidates_by_frequency: bool,
    pub auto_snapshot_selections: bool,
}

impl Default for EditorOptions {
    fn default() -> Self {
        Self {
            easy_symbol_input: false,
            esc_clear_all_buffer: false,
            space_is_select_key: false,
            auto_shift_cursor: false,
            phrase_choice_rearward: false,
            disable_auto_learn_phrase: false,
            auto_commit_threshold: 39,
            candidates_per_page: 10,
            language_mode: LanguageMode::Chinese,
            character_form: CharacterForm::Halfwidth,
            user_phrase_add_dir: UserPhraseAddDirection::Forward,
            conversion_engine: ConversionEngineKind::ChewingEngine,
            enable_fullwidth_toggle_key: true,
            sort_candidates_by_frequency: false,
            auto_snapshot_selections: false,
        }
    }
}

/// An editor can react to KeyEvents and change its state.
pub trait BasicEditor {
    /// Handles a KeyEvent
    fn process_keyevent(&mut self, evt: KeyboardEvent) -> EditorKeyBehavior;
}

/// The internal state of the editor.
trait State: Any + Debug {
    /// Transits the state to next state with the key event.
    fn next(&mut self, shared: &mut SharedState, ev: KeyboardEvent) -> Transition;

    fn spin_ignore(&self) -> Transition {
        Transition::Spin(EditorKeyBehavior::Ignore)
    }
    fn spin_absorb(&self) -> Transition {
        Transition::Spin(EditorKeyBehavior::Absorb)
    }
    fn spin_bell(&self) -> Transition {
        Transition::Spin(EditorKeyBehavior::Bell)
    }
}

#[derive(Debug)]
enum Transition {
    ToState(Box<dyn State>),
    Spin(EditorKeyBehavior),
}

/// Indicates the state change of the editor.
#[derive(Debug, Copy, Clone, PartialEq)]
pub enum EditorKeyBehavior {
    /// The key has no effect so it was ignored.
    Ignore,
    /// The key caused a conversion update.
    Commit,
    /// The key is an error.
    Bell,
    /// The key changed the editing state so was absorbed.
    Absorb,
}

#[derive(Debug)]
pub struct Editor {
    shared: SharedState,
    state: Box<dyn State>,
    /// Keeps the dictionaries loaded for the next editor.
    _static_data: Option<Arc<StaticData>>,
}

/// The dictionaries no one writes to.
#[derive(Debug)]
struct StaticData {
    files: StaticFiles,
    static_dict: StaticDict,
    rare_dict: StaticDict,
    string_table: StringTable,
    lm: StaticLm,
    unihan_dict: UserDict,
    polyphone_dict: UserDict,
}

#[derive(Debug, PartialEq)]
struct StaticFiles {
    static_dict: PathBuf,
    rare_dict: PathBuf,
    static_words: PathBuf,
    static_lm: PathBuf,
    unihan_dict: Option<PathBuf>,
    polyphone_dict: Option<PathBuf>,
}

impl StaticData {
    /// The data an editor of this process still holds, or else loaded: a
    /// program builds a new editor whenever it gets the focus.
    fn load(files: StaticFiles) -> Result<Arc<StaticData>, NewEditorError> {
        static LOADED: Mutex<Weak<StaticData>> = Mutex::new(Weak::new());
        expect_error("Failed to load the dictionaries", || {
            let mut loaded = LOADED.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(data) = loaded.upgrade()
                && data.files == files
            {
                return Ok(data);
            }
            let string_table = StringTable::open_bin(&files.static_words)?;
            // Optional. UserDicts: only that holds words the string table
            // lacks, and reads a rank for each word.
            let user_dict = |path: &Option<PathBuf>| match path {
                Some(path) => UserDict::open(path, string_table.clone()).unwrap_or_else(|err| {
                    error!("{}", err.report());
                    UserDict::new(string_table.clone())
                }),
                None => UserDict::new(string_table.clone()),
            };
            let data = Arc::new(StaticData {
                static_dict: StaticDict::open(&files.static_dict)?,
                rare_dict: StaticDict::open(&files.rare_dict)?,
                lm: StaticLm::open(&files.static_lm, LoadMode::Lazy)?,
                unihan_dict: user_dict(&files.unihan_dict),
                polyphone_dict: user_dict(&files.polyphone_dict),
                string_table,
                files,
            });
            *loaded = Arc::downgrade(&data);
            Ok(data)
        })
    }
}

#[derive(Debug)]
pub(crate) struct SharedState {
    // static_words_path: PathBuf,
    // static_dict_path: PathBuf,
    user_datadir: Option<PathBuf>,
    // static_words: StringTable,
    // static_dict: StaticDict,
    com: CompositionEditor,
    syl: Box<dyn SyllableEditor>,
    conv: Box<dyn ConversionEngine>,
    string_table: StringTable,
    dict: CompositeDict,
    user_dict: UserDict,
    hist_dict: HistoryDict,
    decoder: Decoder,
    abbr: AbbrevTable,
    sym_sel: SymbolSelector,
    options: EditorOptions,
    last_key_behavior: EditorKeyBehavior,

    dirty_level: u16,
    nth_conversion: usize,
    commit_buffer: String,
    notice_buffer: String,
    /// The last characters committed, with their syllables, that the next
    /// composition converts after (`ConversionEngine::convert_after`).
    context: Vec<(Syllable, String)>,
    /// Whether the key being processed committed syllables; any other text it
    /// commits ends the context.
    context_kept: bool,
}

impl Editor {
    pub fn chewing(
        search_path: Option<String>,
        userpath: Option<String>,
    ) -> Result<Editor, NewEditorError> {
        expect_error("Failed to initialize new chewing Editor", || {
            let sp = match (search_path, userpath) {
                (Some(s), Some(u)) => SearchPath::from_system_path_and_user_path(&s, &u),
                (Some(s), None) => SearchPath::from_system_path_and_env(&s),
                (None, Some(u)) => SearchPath::from_user_path_and_env(&u),
                (None, None) => SearchPath::from_env(),
            };

            let static_dict_path = sp
                .find_file("static_dict.bin")
                .ok_or("Failed to find static_dict.bin file")?;
            let rare_dict_path = sp
                .find_file("rare_dict.bin")
                .ok_or("Failed to find rare_dict.bin file")?;
            let static_words_path = sp
                .find_file("static_words.bin")
                .ok_or("Failed to find static_words.bin file")?;
            let static_lm_path = sp
                .find_file("static_lm.bin")
                .ok_or("Failed to find static_lm.bin file")?;

            let static_data = StaticData::load(StaticFiles {
                static_dict: static_dict_path,
                rare_dict: rare_dict_path,
                static_words: static_words_path,
                static_lm: static_lm_path,
                unihan_dict: sp.find_file("unihan_dict.csv"),
                polyphone_dict: sp.find_file("polyphone_dict.csv"),
            })?;
            let string_table = static_data.string_table.clone();

            if let Some(up) = sp.user_datadir() {
                if should_migrate_from_v3(up) {
                    migrate_v3_to_v4(up)?;
                }
            }

            let user_datadir = sp.user_versioned_path();

            if let Some(vp) = &user_datadir
                && !vp.exists()
            {
                let _ = fs::create_dir_all(vp);
            }

            let mut user_dict_path = sp.find_user_file("user_dict.csv");
            if user_dict_path.is_none() {
                if let Some(path) = sp.user_file_path("user_dict.csv") {
                    if let Err(err) = UserDict::init(path) {
                        error!("{}", err.report());
                    }
                }
                // try again
                user_dict_path = sp.find_user_file("user_dict.csv");
            }
            let user_dict = match user_dict_path {
                Some(path) => match UserDict::open(&path, string_table.clone()) {
                    Ok(dict) => dict,
                    Err(err) => {
                        error!("{}", err.report());
                        UserDict::new(string_table.clone())
                    }
                },
                None => UserDict::new(string_table.clone()),
            };

            let mut history_dict_path = sp.find_user_file("history_dict.bin");
            if history_dict_path.is_none() {
                if let Some(path) = sp.user_file_path("history_dict.bin") {
                    if let Err(err) = HistoryDict::init(path) {
                        error!("{}", err.report());
                    }
                }
                // try again
                history_dict_path = sp.find_user_file("history_dict.bin");
            }
            let hist_dict = match history_dict_path {
                Some(path) => match HistoryDict::open(&path, string_table.clone()) {
                    Ok(dict) => dict,
                    Err(err) => {
                        error!("{}", err.report());
                        HistoryDict::new(string_table.clone())
                    }
                },
                None => HistoryDict::new(string_table.clone()),
            };

            let composite_dict = CompositeDict::new(
                static_data.static_dict.clone(),
                static_data.rare_dict.clone(),
                hist_dict.clone(),
                user_dict.clone(),
                static_data.unihan_dict.clone(),
                static_data.polyphone_dict.clone(),
            );

            let word_lattice_builder = LatticeBuilder {
                dict: composite_dict.clone(),
                lookup_strategy: LookupStrategy::Standard,
            };

            let decoder = Decoder {
                lm: static_data.lm.clone(),
                hist: hist_dict.clone(),
                lambda: Decoder::LAMBDA,
            };

            let conversion_engine = Box::new(ChewingEngine {
                word_lattice_builder,
                decoder: decoder.clone(),
                string_table: string_table.clone(),
            });

            let abbrev = match sp.find_file("swkb.dat") {
                Some(swkb_dat) => AbbrevTable::open(swkb_dat)?,
                None => AbbrevTable::new(),
            };
            let sym_sel = match sp.find_file("symbols.dat") {
                Some(symbols_dat) => SymbolSelector::open(symbols_dat)?,
                None => SymbolSelector::new(b"".as_slice())?,
            };

            let mut editor = Editor::new(
                user_datadir,
                conversion_engine,
                string_table,
                composite_dict,
                user_dict,
                hist_dict,
                decoder,
                abbrev,
                sym_sel,
            );
            editor._static_data = Some(static_data);
            Ok(editor)
        })
    }

    pub fn new(
        user_datadir: Option<PathBuf>,
        conv: Box<dyn ConversionEngine>,
        string_table: StringTable,
        dict: CompositeDict,
        user_dict: UserDict,
        hist_dict: HistoryDict,
        decoder: Decoder,
        abbr: AbbrevTable,
        sym_sel: SymbolSelector,
    ) -> Editor {
        Editor {
            shared: SharedState {
                user_datadir,
                com: CompositionEditor::default(),
                syl: Box::new(Standard::new()),
                conv,
                string_table,
                dict,
                user_dict,
                hist_dict,
                decoder,
                abbr,
                sym_sel,
                options: EditorOptions::default(),
                last_key_behavior: EditorKeyBehavior::Absorb,
                dirty_level: 0,
                nth_conversion: 0,
                commit_buffer: String::new(),
                notice_buffer: String::new(),
                context: vec![],
                context_kept: false,
            },
            state: Box::new(Entering),
            _static_data: None,
        }
    }

    pub fn fallback() -> Editor {
        EditorBuilder::new().build()
    }

    pub fn set_syllable_editor(&mut self, syl: Box<dyn SyllableEditor>) {
        self.shared.syl = syl;
        info!("Set syllable editor: {}", self.shared.syl);
    }
    pub fn set_conversion_engine(&mut self, engine: Box<dyn ConversionEngine>) {
        self.shared.conv = engine;
        info!("Set conversion engine: {:?}", self.shared.conv);
    }
    pub fn clear(&mut self) {
        self.state = Box::new(Entering);
        self.shared.clear();
    }
    pub fn ack(&mut self) {
        self.shared.commit_buffer.clear();
    }
    pub fn clear_composition_editor(&mut self) {
        self.shared.com.clear();
    }
    /// Stops converting after what was committed last: the text before the
    /// cursor is something else now (the key went to the program, the caret
    /// moved).
    pub fn forget_context(&mut self) {
        self.shared.context.clear();
    }
    pub fn clear_syllable_editor(&mut self) {
        self.shared.syl.clear();
    }
    pub fn cursor(&self) -> usize {
        self.shared.cursor()
    }
    /// Where the caret shows: at the cursor, except while a phrase is chosen
    /// rearward, when the cursor is on its last symbol and the caret stays
    /// after it.
    pub fn caret(&self) -> usize {
        let any = self.state.as_ref() as &dyn Any;
        match any.downcast_ref::<Selecting>().map(|s| &s.sel) {
            _ if !self.shared.options.phrase_choice_rearward => self.cursor(),
            Some(Selector::Phrase(sel)) => sel.end(),
            Some(Selector::SpecialSymmbol(_)) => self.cursor() + 1,
            _ => self.cursor(),
        }
    }

    // TODO: deprecate other direct set methods
    pub fn editor_options(&self) -> EditorOptions {
        self.shared.options
    }
    pub fn set_editor_options<F>(&mut self, update_op: F)
    where
        F: FnOnce(&mut EditorOptions),
    {
        let old = self.shared.options;
        update_op(&mut self.shared.options);
        if self.shared.options.language_mode != old.language_mode {
            self.cancel_entering_syllable();
        }
        if self.shared.options.conversion_engine != old.conversion_engine {
            self.shared.conv = match self.shared.options.conversion_engine {
                ConversionEngineKind::SimpleEngine => Box::new(SimpleEngine {
                    string_table: self.shared.string_table.clone(),
                    dict: self.shared.dict.clone(),
                }),
                ConversionEngineKind::ChewingEngine => Box::new(ChewingEngine {
                    word_lattice_builder: LatticeBuilder {
                        dict: self.shared.dict.clone(),
                        lookup_strategy: LookupStrategy::Standard,
                    },
                    decoder: self.shared.decoder.clone(),
                    string_table: self.shared.string_table.clone(),
                }),
                ConversionEngineKind::FuzzyChewingEngine => Box::new(ChewingEngine {
                    word_lattice_builder: LatticeBuilder {
                        dict: self.shared.dict.clone(),
                        lookup_strategy: LookupStrategy::FuzzyPartialPrefix,
                    },
                    decoder: self.shared.decoder.clone(),
                    string_table: self.shared.string_table.clone(),
                }),
            }
        }
    }
    pub fn entering_syllable(&self) -> bool {
        !self.shared.syl.is_empty()
    }
    pub fn syllable_buffer(&self) -> Syllable {
        self.shared.syl.read()
    }
    pub fn syllable_buffer_display(&self) -> String {
        self.shared
            .syl
            .key_seq()
            .unwrap_or_else(|| self.shared.syl.read().to_string())
    }
    pub fn symbols(&self) -> &[Symbol] {
        self.shared.com.symbols()
    }
    pub fn user_dict(&self) -> &UserDict {
        &self.shared.user_dict
    }
    pub fn learn_phrase(
        &mut self,
        syllables: &[Syllable],
        phrase: &str,
    ) -> Result<(), EditorError> {
        let Some(syllables) = self.shared.reading(syllables, phrase) else {
            return expect_error("Failed to learn phrase", || {
                bail!("no reading of {phrase} matches {syllables:?}");
            });
        };
        self.shared.learn_phrase(&syllables, phrase)
    }
    pub fn unlearn_phrase(
        &mut self,
        syllables: &[Syllable],
        phrase: &str,
    ) -> Result<(), EditorError> {
        self.shared.unlearn_phrase(syllables, phrase)
    }
    /// All candidates after current page
    pub fn paginated_candidates(&self) -> Result<Vec<String>, EditorError> {
        expect_error("Unable to return paginated candidate list", || {
            let any = self.state.as_ref() as &dyn Any;
            if let Some(selecting) = any.downcast_ref::<Selecting>() {
                Ok(selecting
                    .candidates(&self.shared)
                    .into_iter()
                    .skip(selecting.page_no * self.shared.options.candidates_per_page)
                    .collect())
            } else {
                bail!("Editor is not in selecting state");
            }
        })
    }
    pub fn all_candidates(&self) -> Result<Vec<String>, EditorError> {
        expect_error("Unable to return candidate list", || {
            let any = self.state.as_ref() as &dyn Any;
            if let Some(selecting) = any.downcast_ref::<Selecting>() {
                Ok(selecting.candidates(&self.shared))
            } else {
                bail!("Editor is not in selecting state");
            }
        })
    }
    pub fn current_page_no(&self) -> Result<usize, EditorError> {
        expect_error("Unable to return current page number", || {
            let any = self.state.as_ref() as &dyn Any;
            if let Some(selecting) = any.downcast_ref::<Selecting>() {
                Ok(selecting.page_no)
            } else {
                bail!("Editor is not in selecting state");
            }
        })
    }
    pub fn total_page(&self) -> Result<usize, EditorError> {
        expect_error("Unable to return total page number", || {
            let any = self.state.as_ref() as &dyn Any;
            if let Some(selecting) = any.downcast_ref::<Selecting>() {
                Ok(selecting.total_page(&self.shared))
            } else {
                bail!("Editor is not in selecting state");
            }
        })
    }
    pub fn select(&mut self, n: usize) -> Result<(), EditorError> {
        expect_error("Unable to select candidate", || {
            let any = self.state.as_mut() as &mut dyn Any;
            let selecting = match any.downcast_mut::<Selecting>() {
                Some(selecting) => selecting,
                None => bail!("Editor is not in selecting state"),
            };
            match selecting.select(&mut self.shared, n) {
                Transition::ToState(to_state) => {
                    self.shared.last_key_behavior = EditorKeyBehavior::Absorb;
                    self.state = to_state;
                }
                Transition::Spin(behavior) => self.shared.last_key_behavior = behavior,
            }
            if self.shared.last_key_behavior == EditorKeyBehavior::Absorb {
                self.shared.try_auto_commit();
            }
            if self.shared.last_key_behavior == EditorKeyBehavior::Bell {
                bail!("Editor is not in selecting state");
            } else {
                Ok(())
            }
        })
    }
    pub fn cancel_selecting(&mut self) -> Result<(), EditorError> {
        expect_error("Unable to cancel select candidate", || {
            if self.is_selecting() {
                self.shared.cancel_selecting();
                self.state = Box::new(Entering);
                Ok(())
            } else {
                bail!("Editor is not in selecting state");
            }
        })
    }
    pub fn cancel_entering_syllable(&mut self) {
        self.shared.syl.clear();
        self.state = Box::new(Entering);
    }
    pub fn last_key_behavior(&self) -> EditorKeyBehavior {
        self.shared.last_key_behavior
    }
    pub fn is_entering(&self) -> bool {
        let any = self.state.as_ref() as &dyn Any;
        any.is::<Entering>()
    }
    pub fn is_selecting(&self) -> bool {
        let any = self.state.as_ref() as &dyn Any;
        any.is::<Selecting>()
    }
    pub fn intervals(&self) -> impl Iterator<Item = Interval> {
        self.shared.intervals()
    }
    pub fn len(&self) -> usize {
        self.shared.com.len()
    }
    pub fn is_empty(&self) -> bool {
        self.shared.com.is_empty()
    }
    pub fn hypotheses(&self) -> Vec<Outcome> {
        self.shared.hypotheses()
    }
    /// TODO: doc, rename this to `render`?
    pub fn display(&self) -> String {
        self.shared
            .conversion()
            .into_iter()
            .map(|interval| interval.text)
            .collect::<String>()
    }
    // TODO: decide the return type
    pub fn display_commit(&self) -> &str {
        &self.shared.commit_buffer
    }
    pub fn commit(&mut self) -> Result<(), EditorError> {
        expect_error("Unable to commit input", || {
            if self.shared.com.is_empty() {
                bail!("Commit buffer is empty");
            }
            self.shared.commit();
            Ok(())
        })
    }
    pub fn has_next_selection_point(&self) -> bool {
        let any = self.state.as_ref() as &dyn Any;
        if let Some(s) = any.downcast_ref::<Selecting>() {
            match &s.sel {
                Selector::Phrase(s) => s.next_selection_point(&self.shared.dict).is_some(),
                Selector::Symbol(_) => false,
                Selector::SpecialSymmbol(_) => false,
            }
        } else {
            false
        }
    }
    pub fn has_prev_selection_point(&self) -> bool {
        let any = self.state.as_ref() as &dyn Any;
        if let Some(s) = any.downcast_ref::<Selecting>() {
            match &s.sel {
                Selector::Phrase(s) => s.prev_selection_point(&self.shared.dict).is_some(),
                Selector::Symbol(_) => false,
                Selector::SpecialSymmbol(_) => false,
            }
        } else {
            false
        }
    }
    pub fn jump_to_next_selection_point(&mut self) -> Result<(), EditorError> {
        expect_error("Unable to set selection poiont", || {
            let any = self.state.as_mut() as &mut dyn Any;
            if let Some(s) = any.downcast_mut::<Selecting>() {
                match &mut s.sel {
                    Selector::Phrase(s) => Ok(s.jump_to_next_selection_point(&self.shared.dict)?),
                    _ => bail!("Editor is not in selecting state"),
                }
            } else {
                bail!("Editor is not in selecting state");
            }
        })
    }
    pub fn jump_to_prev_selection_point(&mut self) -> Result<(), EditorError> {
        expect_error("Unable to set selection poiont", || {
            let any = self.state.as_mut() as &mut dyn Any;
            if let Some(s) = any.downcast_mut::<Selecting>() {
                match &mut s.sel {
                    Selector::Phrase(s) => Ok(s.jump_to_prev_selection_point(&self.shared.dict)?),
                    _ => bail!("Editor is not in selecting state"),
                }
            } else {
                bail!("Editor is not in selecting state");
            }
        })
    }
    pub fn jump_to_first_selection_point(&mut self) -> Result<(), EditorError> {
        expect_error("Unable to set selection poiont", || {
            let any = self.state.as_mut() as &mut dyn Any;
            if let Some(s) = any.downcast_mut::<Selecting>() {
                match &mut s.sel {
                    Selector::Phrase(s) => {
                        s.jump_to_first_selection_point(&self.shared.dict);
                        Ok(())
                    }
                    _ => bail!("Editor is not in selecting state"),
                }
            } else {
                bail!("Editor is not in selecting state");
            }
        })
    }
    pub fn jump_to_last_selection_point(&mut self) -> Result<(), EditorError> {
        expect_error("Unable to set selection poiont", || {
            let any = self.state.as_mut() as &mut dyn Any;
            if let Some(s) = any.downcast_mut::<Selecting>() {
                match &mut s.sel {
                    Selector::Phrase(s) => {
                        s.jump_to_last_selection_point(&self.shared.dict);
                        Ok(())
                    }
                    _ => bail!("Editor is not in selecting state"),
                }
            } else {
                bail!("Editor is not in selecting state");
            }
        })
    }
    pub fn start_selecting(&mut self) -> Result<(), EditorError> {
        expect_error("Unable to start selecting", || {
            let any = self.state.as_mut() as &mut dyn Any;
            let transition = if let Some(s) = any.downcast_mut::<Entering>() {
                s.start_selecting(&mut self.shared)
            } else if let Some(s) = any.downcast_mut::<EnteringSyllable>() {
                // Force entering selection
                s.start_selecting(&mut self.shared)
            } else {
                Transition::Spin(EditorKeyBehavior::Bell)
            };
            match transition {
                Transition::ToState(to_state) => {
                    self.shared.last_key_behavior = EditorKeyBehavior::Absorb;
                    self.state = to_state;
                }
                Transition::Spin(behavior) => self.shared.last_key_behavior = behavior,
            }
            if self.is_selecting() {
                Ok(())
            } else {
                bail!("Current Editor state cannot transit to selecting");
            }
        })
    }
    pub fn notification(&self) -> &str {
        &self.shared.notice_buffer
    }
    /// Writes what was learned since the last flush.
    pub fn flush(&self) {
        let Some(dir) = &self.shared.user_datadir else {
            return;
        };
        let (user_dict, hist_dict) = (&self.shared.user_dict, &self.shared.hist_dict);
        let mut hasher = DefaultHasher::new();

        1.hash(&mut hasher);
        if user_dict.is_changed() {
            let mut data = vec![];
            let written = user_dict
                .to_writer(&mut data)
                .map_err(|err| err.to_string())
                .and_then(|_| replace_file(&dir.join("user_dict.csv"), hasher.finish(), &data));
            match written {
                Ok(()) => user_dict.set_unchanged(),
                Err(err) => error!("Unable to write user dict file: {err}"),
            }
        }

        2.hash(&mut hasher);
        if hist_dict.is_changed() {
            let mut data = vec![];
            let written = hist_dict
                .to_writer(&mut data)
                .map_err(|err| err.to_string())
                .and_then(|_| replace_file(&dir.join("history_dict.bin"), hasher.finish(), &data));
            match written {
                Ok(()) => hist_dict.set_unchanged(),
                Err(err) => error!("Unable to write history dict file: {err}"),
            }
        }
    }
}

/// Writes `data` beside `path` first, so a program ending halfway leaves
/// `path` as it was.
fn replace_file(path: &Path, temp_name: u64, data: &[u8]) -> Result<(), String> {
    let temp_path = path.with_file_name(format!("{temp_name:x}.tmp"));
    let mut file_options = File::options();
    file_options.create(true).write(true).truncate(true);

    #[cfg(target_family = "unix")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        file_options.mode(0o600);
    }
    file_options
        .open(&temp_path)
        .and_then(|mut file| file.write_all(data))
        .and_then(|_| fs::rename(&temp_path, path))
        .map_err(|err| err.to_string())
}

impl SharedState {
    fn clear(&mut self) {
        self.last_key_behavior = EditorKeyBehavior::Absorb;
        self.com.clear();
        self.syl.clear();
        self.commit_buffer.clear();
        self.notice_buffer.clear();
        self.nth_conversion = 0;
        self.context.clear();
    }
    fn conversion(&self) -> Vec<Interval> {
        let paths = self.hypotheses();
        if paths.is_empty() {
            return vec![];
        }
        paths[self.nth_conversion % paths.len()].intervals.clone()
    }
    fn hypotheses(&self) -> Vec<Outcome> {
        self.conv.convert_after(self.com.as_ref(), &self.context)
    }
    /// Adds what `intervals` commit, up to `end` in the composition, to the
    /// context. Only a run of syllables makes one: a symbol or a letter in
    /// between starts it over.
    fn keep_context(&mut self, intervals: &[Interval], end: usize) {
        // Enough for most words running on from it; every conversion looks
        // the context up again.
        const CONTEXT_LEN: usize = 4;
        for it in intervals.iter().take_while(|it| it.end <= end) {
            let chars: Vec<&str> = it.text.as_bytes().graphemes().collect();
            let syllables: Option<Vec<Syllable>> = self.com.symbols()[it.start..it.end]
                .iter()
                .map(Symbol::to_syllable)
                .collect();
            match syllables {
                Some(syllables) if syllables.len() == chars.len() => self.context.extend(
                    syllables
                        .into_iter()
                        .zip(chars.into_iter().map(String::from)),
                ),
                _ => self.context.clear(),
            }
        }
        let excess = self.context.len().saturating_sub(CONTEXT_LEN);
        self.context.drain(..excess);
        self.context_kept = true;
    }
    fn intervals(&self) -> impl DoubleEndedIterator<Item = Interval> + use<> {
        self.conversion().into_iter()
    }
    fn snapshot(&mut self, force: bool, flex: usize) {
        if !force && !self.options.auto_snapshot_selections {
            return;
        }
        let mut should_skip = flex;
        for interval in self.intervals().rev() {
            if should_skip > interval.len() {
                should_skip -= interval.len();
                continue;
            }
            if interval.is_phrase {
                let wid = self.string_table.intern(&interval.text);
                self.com.select(Selection {
                    start: interval.start,
                    end: interval.end,
                    wid,
                });
            }
        }
        self.nth_conversion = 0;
        debug!("snapshot current composition: {}", self.com);
    }
    fn cursor(&self) -> usize {
        self.com.cursor()
    }
    /// The syllables to learn `phrase` under. Pinyin types syllables without
    /// tones, or only their initials; stored so, a word would come up in
    /// zhuyin, where tone 1 has no tone mark. So the dictionaries tell: the
    /// whole phrase first, then each character of one put together from
    /// single ones.
    fn reading(&self, syllables: &[Syllable], phrase: &str) -> Option<Vec<Syllable>> {
        if self.options.conversion_engine != ConversionEngineKind::FuzzyChewingEngine {
            return Some(syllables.to_vec());
        }
        let find = |syllables: &[Syllable], text: &str| {
            self.dict
                .fuzzy_readings(syllables)
                .into_iter()
                .find(|(_, wid)| self.string_table.get_text(*wid).as_deref() == Some(text))
                .map(|(reading, _)| reading)
        };
        if let Some(reading) = find(syllables, phrase) {
            return Some(reading);
        }
        let chars: Vec<&str> = phrase.as_bytes().graphemes().collect();
        if chars.len() < 2 || chars.len() != syllables.len() {
            return None;
        }
        syllables
            .iter()
            .zip(chars)
            .map(|(syllable, char)| find(&[*syllable], char).map(|reading| reading[0]))
            .collect()
    }
    fn learn_phrase_in_range_notify(
        &mut self,
        start: usize,
        end: usize,
    ) -> Result<(), EditorError> {
        expect_error("Unable to learn phrase", || {
            let result = self.learn_phrase_in_range_quiet(start, end);
            match &result {
                Ok(phrase) => {
                    self.notice_buffer = format!("加入：{phrase}");
                    Ok(())
                }
                Err(msg) => {
                    msg.clone_into(&mut self.notice_buffer);
                    bail!("{}", msg)
                }
            }
        })
    }
    // FIXME enhance user visible reporting
    fn learn_phrase_in_range_quiet(&mut self, start: usize, end: usize) -> Result<String, String> {
        if end > self.com.len() {
            return Err("加詞失敗：字數不符或夾雜符號".to_owned());
        }
        let symbols = self.com.symbols()[start..end].to_vec();
        if symbols.iter().any(Symbol::is_char) {
            return Err("加詞失敗：字數不符或夾雜符號".to_owned());
        }
        let syllables: Vec<Syllable> = symbols
            .iter()
            .map(|s| s.to_syllable().unwrap_or_default())
            .collect();
        // FIXME
        let phrase = self
            .conversion()
            .into_iter()
            .map(|interval| interval.text)
            .collect::<String>()
            .as_bytes()
            .graphemes()
            .skip(start)
            .take(end - start)
            .collect::<String>();
        let Some(syllables) = self.reading(&syllables, &phrase) else {
            return Err("加詞失敗：找不到讀音".to_owned());
        };
        if self
            .user_dict
            .lookup(&syllables, LookupStrategy::Standard)
            .into_iter()
            .any(|(wid, _)| self.string_table.get_text(wid).is_some_and(|s| s == phrase))
        {
            return Err(format!("已有：{phrase}"));
        }
        let result = self
            .learn_phrase(&syllables, &phrase)
            .map_err(|_| "加詞失敗：字數不符或夾雜符號".to_owned());
        if result.is_ok() {
            self.dirty_level += 1;
        }
        result.map(|_| phrase)
    }
    fn learn_phrase(&mut self, syllables: &[Syllable], phrase: &str) -> Result<(), EditorError> {
        expect_error("Failed to learn phrase", || {
            if syllables.len() != phrase.as_bytes().graphemes().count() {
                warn!(
                    "syllables({:?})[{}] and phrase({})[{}] has different length",
                    &syllables,
                    syllables.len(),
                    &phrase,
                    phrase.as_bytes().graphemes().count()
                );
                bail!(
                    "syllables({:?})[{}] and phrase({})[{}] has different length",
                    &syllables,
                    syllables.len(),
                    &phrase,
                    phrase.as_bytes().graphemes().count()
                );
            }
            let wid = self.string_table.intern(phrase);
            let phrases = self.user_dict.lookup(syllables, LookupStrategy::Standard);
            if !phrases.iter().any(|p| p.0 == wid) {
                self.user_dict.insert(syllables, phrase);
                return Ok(());
            }
            self.hist_dict
                .observe_unigram(self.hist_dict.new_gen(), syllables, phrase);
            self.dirty_level += 1;
            Ok(())
        })
    }
    fn unlearn_phrase(&mut self, syllables: &[Syllable], phrase: &str) -> Result<(), EditorError> {
        if self.options.conversion_engine == ConversionEngineKind::FuzzyChewingEngine {
            // Stored under the real syllables (see reading), or as typed
            // before that; a fuzzy lookup finds both.
            for (key, _) in self.user_dict.fuzzy_readings(syllables) {
                self.user_dict.remove(&key, phrase);
            }
            for (key, _) in self.hist_dict.fuzzy_readings(syllables) {
                self.hist_dict.remove(&key, phrase);
            }
        } else {
            self.user_dict.remove(syllables, phrase);
            self.hist_dict.remove(syllables, phrase);
        }
        self.dirty_level += 1;
        Ok(())
    }
    fn switch_language_mode(&mut self) {
        self.options = EditorOptions {
            language_mode: match self.options.language_mode {
                LanguageMode::English => LanguageMode::Chinese,
                LanguageMode::Chinese => LanguageMode::English,
            },
            ..self.options
        };
    }
    fn switch_character_form(&mut self) {
        self.options = EditorOptions {
            character_form: match self.options.character_form {
                CharacterForm::Halfwidth => CharacterForm::Fullwidth,
                CharacterForm::Fullwidth => CharacterForm::Halfwidth,
            },
            ..self.options
        };
    }
    fn cancel_selecting(&mut self) {
        self.com.pop_cursor();
    }
    fn commit(&mut self) {
        self.commit_buffer.clear();
        let intervals = self.conversion();
        debug!("commit {}", self.com);
        if !self.options.disable_auto_learn_phrase {
            self.auto_learn(&intervals);
            self.learn_choices(&intervals);
        }
        self.keep_context(&intervals, self.com.len());
        let output = intervals
            .into_iter()
            .map(|interval| interval.text)
            .collect::<String>();
        self.commit_buffer.push_str(&output);
        self.com.clear();
        self.nth_conversion = 0;
        self.last_key_behavior = EditorKeyBehavior::Commit;
    }
    fn try_auto_commit(&mut self) {
        let len = self.com.len();
        if len <= self.options.auto_commit_threshold {
            return;
        }
        let intervals: Vec<_> = self.intervals().collect();

        let mut remove = 0;
        self.commit_buffer.clear();
        for it in &intervals {
            self.commit_buffer.push_str(&it.text);
            remove += it.len();
            if len - remove <= self.options.auto_commit_threshold {
                break;
            }
        }
        self.keep_context(&intervals, remove);
        self.com.remove_front(remove);
        debug!(
            "buffer has {} symbols left after auto commit",
            self.com.len()
        );
        self.last_key_behavior = EditorKeyBehavior::Commit;
    }
    /// Counts what the user picked: picked often enough, a word comes first
    /// for its reading (see `HistoryDict::observe_choice`).
    fn learn_choices(&mut self, intervals: &[Interval]) {
        for (start, end, word) in picked_words(intervals, self.com.selections()) {
            let syllables: Vec<Syllable> = self.com.symbols()[start..end]
                .iter()
                .map(|s| s.to_syllable().unwrap_or_default())
                .collect();
            if let Some(syllables) = self.reading(&syllables, &word) {
                self.hist_dict.observe_choice(&syllables, &word);
                self.dirty_level += 1;
            }
        }
    }
    fn auto_learn(&mut self, intervals: &[Interval]) {
        let g = self.hist_dict.new_gen();
        let mut prev: Option<String> = None;
        for (syllables, word) in collect_new_phrases(intervals, self.com.symbols()) {
            if let Some(syllables) = self.reading(&syllables, &word) {
                self.hist_dict.observe_unigram(g, &syllables, &word);
            }
            if let Some(prev) = prev {
                self.hist_dict.observe_bigram(g, &prev, &word);
            }
            prev = Some(word);
            self.dirty_level += 1;
        }
    }
}

/// The words picked from the candidates in `intervals`, and each run of
/// single characters from its first pick to its last: picking 是 and then
/// 時 makes 是時 a word, as the dictionary has none.
fn picked_words(intervals: &[Interval], selections: &[Selection]) -> Vec<(usize, usize, String)> {
    let picked = |it: &Interval| {
        it.is_phrase
            && selections
                .iter()
                .any(|s| s.start == it.start && s.end == it.end)
    };
    let mut words: Vec<_> = intervals
        .iter()
        .filter(|it| picked(it))
        .map(|it| (it.start, it.end, it.text.to_string()))
        .collect();
    let single = |it: &Interval| it.is_phrase && it.len() == 1;
    for run in intervals.chunk_by(|a, b| single(a) && single(b) && a.end == b.start) {
        if let (Some(first), Some(last)) = (
            run.iter().position(|it| picked(it)),
            run.iter().rposition(|it| picked(it)),
        ) && first < last
            && last - first < SyllableVec::MAX_LEN
        {
            let run = &run[first..=last];
            let text = run.iter().map(|it| &*it.text).collect();
            words.push((run[0].start, run[run.len() - 1].end, text));
        }
    }
    words
}

fn collect_new_phrases(intervals: &[Interval], symbols: &[Symbol]) -> Vec<(Vec<Syllable>, String)> {
    debug!("intervals {:?}", intervals);
    let mut pending = String::new();
    let mut syllables = Vec::new();
    let mut phrases = vec![];
    let mut collect = |syllables, pending| {
        if !phrases.iter().any(|(_, p)| p == &pending) {
            debug!("autolearn {:?} as {}", &syllables, &pending);
            phrases.push((syllables, pending))
        }
    };
    // Step 1. collect all intervals
    for interval in intervals.iter().filter(|it| it.len() > 1 && it.is_phrase) {
        let syllables = symbols[interval.start..interval.end]
            .iter()
            .map(|s| s.to_syllable().unwrap())
            .collect();
        let pending = interval.text.clone().into_string();
        collect(syllables, pending);
    }
    // Step 2. collect all intervals with length one including break words
    for interval in intervals {
        if interval.is_phrase && interval.len() == 1 && syllables.len() < SyllableVec::MAX_LEN {
            pending.push_str(&interval.text);
            syllables.extend(
                symbols[interval.start..interval.end]
                    .iter()
                    .map(|s| s.to_syllable().unwrap()),
            );
        } else if !pending.is_empty() {
            collect(mem::take(&mut syllables), mem::take(&mut pending));
        }
    }
    if !pending.is_empty() {
        collect(syllables, pending);
    }
    phrases
}

impl BasicEditor for Editor {
    fn process_keyevent(&mut self, key_event: KeyboardEvent) -> EditorKeyBehavior {
        debug!("process {}", key_event);
        // reset?
        self.shared.notice_buffer.clear();
        if self.shared.last_key_behavior == EditorKeyBehavior::Commit {
            self.shared.commit_buffer.clear();
        }
        self.shared.context_kept = false;

        let orig_nth_conv = self.shared.nth_conversion;
        match self.state.next(&mut self.shared, key_event) {
            Transition::ToState(to_state) => {
                self.shared.last_key_behavior = EditorKeyBehavior::Absorb;
                self.state = to_state;
            }
            Transition::Spin(behavior) => self.shared.last_key_behavior = behavior,
        }

        if self.shared.options.conversion_engine == ConversionEngineKind::SimpleEngine
            && self.is_entering()
            && !self.shared.com.is_empty()
        {
            self.shared.commit();
        }

        if self.is_entering() && self.shared.last_key_behavior == EditorKeyBehavior::Absorb {
            self.shared.try_auto_commit();
        }
        // A punctuation mark, a space or a letter went out on its own.
        if self.shared.last_key_behavior == EditorKeyBehavior::Commit && !self.shared.context_kept {
            self.shared.context.clear();
        }
        if self.shared.nth_conversion > 0 && self.shared.nth_conversion == orig_nth_conv {
            // Force snapshot if the user Tab multiple times and then
            // start typing or move the cursor
            self.shared.snapshot(true, 0);
        } else if self.shared.nth_conversion == 0 {
            // Only try to auto snapshot if we didn't change the conversion candidate
            self.shared.snapshot(false, 5);
        }
        debug!("last_key_behavior = {:?}", self.shared.last_key_behavior);
        debug!("comp: {:?}", &self.shared.com);
        const DIRTY_THRESHOLD: u16 = 0;
        if self.shared.dirty_level > DIRTY_THRESHOLD {
            let _ = self.flush();
            self.shared.dirty_level = 0;
        }
        self.shared.last_key_behavior
    }
}

#[derive(Debug)]
struct Entering;

#[derive(Debug)]
struct EnteringSyllable;

#[derive(Debug)]
struct Selecting {
    page_no: usize,
    action: SelectingAction,
    sel: Selector,
}

#[derive(Debug)]
enum SelectingAction {
    Insert,
    Replace,
}

#[derive(Debug)]
enum Selector {
    Phrase(PhraseSelector),
    Symbol(SymbolSelector),
    SpecialSymmbol(SpecialSymbolSelector),
}

#[derive(Debug)]
struct Highlighting {
    moving_cursor: usize,
}

impl Entering {
    fn start_selecting(&self, editor: &mut SharedState) -> Transition {
        match editor.com.symbol_for_select(editor.options.phrase_choice_rearward) {
            Some(symbol) => {
                if symbol.is_syllable() {
                    Transition::ToState(Box::new(Selecting::new_phrase(editor)))
                } else {
                    Transition::ToState(Box::new(Selecting::new_special_symbol(editor, symbol)))
                }
            }
            None => self.spin_ignore(),
        }
    }
    fn start_selecting_or_input_space(&self, editor: &mut SharedState) -> Transition {
        debug!("buffer {}", editor.com);
        match editor.com.symbol_for_select(editor.options.phrase_choice_rearward) {
            Some(symbol) => {
                if symbol.is_syllable() {
                    Transition::ToState(Box::new(Selecting::new_phrase(editor)))
                } else {
                    Transition::ToState(Box::new(Selecting::new_special_symbol(editor, symbol)))
                }
            }
            None if editor.com.is_empty() => {
                match editor.options.character_form {
                    CharacterForm::Halfwidth => editor.commit_buffer.push(' '),
                    CharacterForm::Fullwidth => editor.commit_buffer.push('　'),
                }
                self.spin_commit()
            }
            None => self.spin_ignore(),
        }
    }
    fn start_symbol_input(&self, editor: &mut SharedState) -> Transition {
        if editor.sym_sel.is_empty() {
            self.spin_bell()
        } else {
            Transition::ToState(Box::new(Selecting::new_symbol(editor)))
        }
    }
    fn start_enter_syllable(&self) -> Transition {
        Transition::ToState(Box::new(EnteringSyllable))
    }
    fn start_highlighting(&self, start_cursor: usize) -> Transition {
        Transition::ToState(Box::new(Highlighting::new(start_cursor)))
    }
    fn spin_commit(&self) -> Transition {
        Transition::Spin(EditorKeyBehavior::Commit)
    }
}

impl State for Entering {
    fn next(&mut self, shared: &mut SharedState, ev: KeyboardEvent) -> Transition {
        match ev.ksym {
            SYM_BACKSPACE => {
                if shared.com.is_empty() {
                    self.spin_ignore()
                } else {
                    shared.com.remove_before_cursor();
                    self.spin_absorb()
                }
            }
            SYM_CAPSLOCK => {
                shared.switch_language_mode();
                self.spin_absorb()
            }
            code if ev.ksym.is_digit() && ev.is_state_on(KeyState::Control) => {
                let n = code.to_digit().unwrap_or_default() as usize;
                if n == 0 || n == 1 {
                    return self.start_symbol_input(shared);
                }
                let result = match shared.options.user_phrase_add_dir {
                    UserPhraseAddDirection::Forward => {
                        shared.learn_phrase_in_range_notify(shared.cursor(), shared.cursor() + n)
                    }
                    UserPhraseAddDirection::Backward => {
                        if shared.cursor() >= n {
                            shared
                                .learn_phrase_in_range_notify(shared.cursor() - n, shared.cursor())
                        } else {
                            "加詞失敗：字數不符或夾雜符號".clone_into(&mut shared.notice_buffer);
                            return self.spin_bell();
                        }
                    }
                };
                match result {
                    Ok(_) => self.spin_absorb(),
                    Err(_) => self.spin_bell(),
                }
            }
            SYM_RETURN | SYM_ESC | SYM_TAB | SYM_HOME | SYM_END | SYM_LEFT | SYM_RIGHT | SYM_UP
            | SYM_DOWN | SYM_PAGEUP | SYM_PAGEDOWN
                if shared.com.is_empty() =>
            {
                self.spin_ignore()
            }
            SYM_TAB if shared.com.is_end_of_buffer() => {
                shared.nth_conversion += 1;
                self.spin_absorb()
            }
            SYM_TAB => {
                let interval_ends: Vec<_> = shared.conversion().iter().map(|it| it.end).collect();
                if interval_ends.contains(&shared.cursor()) {
                    shared.com.insert_glue();
                } else {
                    shared.com.insert_break();
                }
                self.spin_absorb()
            }
            // DoubleTab => {
            //     // editor.reset_user_break_and_connect_at_cursor();
            //     (EditorKeyBehavior::Absorb, &Entering)
            // }
            SYM_DELETE => {
                if shared.com.is_end_of_buffer() {
                    self.spin_ignore()
                } else {
                    shared.com.remove_after_cursor();
                    self.spin_absorb()
                }
            }
            SYM_HOME => {
                // shared.snapshot();
                shared.com.move_cursor_to_beginning();
                self.spin_absorb()
            }
            SYM_LEFT if ev.is_state_on(KeyState::Shift) => {
                if shared.com.is_beginning_of_buffer() {
                    return self.spin_ignore();
                }
                // shared.snapshot();
                self.start_highlighting(shared.cursor() - 1)
            }
            SYM_RIGHT if ev.is_state_on(KeyState::Shift) => {
                if shared.com.is_end_of_buffer() {
                    return self.spin_ignore();
                }
                // shared.snapshot();
                self.start_highlighting(shared.cursor() + 1)
            }
            SYM_LEFT => {
                // shared.snapshot();
                shared.com.move_cursor_left(1);
                self.spin_absorb()
            }
            SYM_RIGHT => {
                // shared.snapshot();
                shared.com.move_cursor_right(1);
                self.spin_absorb()
            }
            SYM_UP => self.spin_ignore(),
            SYM_SPACE
                if ev.is_state_on(KeyState::Shift)
                    && shared.options.enable_fullwidth_toggle_key =>
            {
                shared.switch_character_form();
                self.spin_absorb()
            }
            SYM_SPACE
                if shared.options.space_is_select_key
                    && shared.options.language_mode == LanguageMode::Chinese =>
            {
                self.start_selecting_or_input_space(shared)
            }
            SYM_DOWN => {
                debug!("buffer {}", shared.com);
                self.start_selecting(shared)
            }
            SYM_END | SYM_PAGEUP | SYM_PAGEDOWN => {
                // shared.snapshot();
                shared.com.move_cursor_to_end();
                self.spin_absorb()
            }
            SYM_RETURN => {
                shared.commit();
                self.spin_commit()
            }
            SYM_ESC => {
                if shared.options.esc_clear_all_buffer && !shared.com.is_empty() {
                    shared.com.clear();
                    self.spin_absorb()
                } else {
                    self.spin_ignore()
                }
            }
            _ if ev.ksym.is_keypad() && ev.is_state_on(KeyState::NumLock) => {
                if shared.com.is_empty() {
                    shared.commit_buffer.clear();
                    shared.commit_buffer.push(ev.ksym.to_unicode());
                    self.spin_commit()
                } else {
                    shared.com.insert(Symbol::from(ev.ksym.to_unicode()));
                    self.spin_absorb()
                }
            }
            _ => {
                if shared.nth_conversion != 0 {
                    shared.snapshot(true, 0);
                }
                match shared.options.language_mode {
                    LanguageMode::Chinese if ev.ksym == SYM_GRAVE && !ev.has_modifiers() => {
                        self.start_symbol_input(shared)
                    }
                    LanguageMode::Chinese if ev.ksym == SYM_SPACE => {
                        match shared.options.character_form {
                            CharacterForm::Halfwidth => {
                                if shared.com.is_empty() {
                                    shared.commit_buffer.clear();
                                    shared.commit_buffer.push(ev.ksym.to_unicode());
                                    self.spin_commit()
                                } else {
                                    shared.com.insert(Symbol::from(ev.ksym.to_unicode()));
                                    self.spin_absorb()
                                }
                            }
                            CharacterForm::Fullwidth => {
                                let char_ = full_width_symbol_input(ev.ksym.to_unicode()).unwrap();
                                if shared.com.is_empty() {
                                    shared.commit_buffer.clear();
                                    shared.commit_buffer.push(char_);
                                    self.spin_commit()
                                } else {
                                    shared.com.insert(Symbol::from(char_));
                                    self.spin_absorb()
                                }
                            }
                        }
                    }
                    LanguageMode::Chinese => {
                        if shared.options.easy_symbol_input && ev.is_state_on(KeyState::Shift) {
                            // Priortize symbol input
                            if let Some(expended) = shared.abbr.find_abbrev(ev.ksym.to_unicode()) {
                                expended
                                    .as_bytes()
                                    .graphemes()
                                    .for_each(|ch| shared.com.insert(Symbol::from(ch)));
                                shared.snapshot(false, 0);
                                return self.spin_absorb();
                            }
                        }
                        if !ev.has_modifiers() && KeyBehavior::Absorb == shared.syl.key_press(ev) {
                            return self.start_enter_syllable();
                        }
                        if let Some(symbol) = special_symbol_input(ev.ksym.to_unicode()) {
                            shared.com.insert(Symbol::from(symbol));
                            shared.snapshot(false, 0);
                            return self.spin_absorb();
                        }
                        if ev.ksym.is_unicode() {
                            match shared.options.character_form {
                                CharacterForm::Halfwidth => {
                                    if shared.com.is_empty() {
                                        // FIXME we should ignore these keys if pre-edit is empty
                                        shared.commit_buffer.clear();
                                        shared.commit_buffer.push(ev.ksym.to_unicode());
                                        return self.spin_commit();
                                    } else {
                                        shared.com.insert(Symbol::from(ev.ksym.to_unicode()));
                                        return self.spin_absorb();
                                    }
                                }
                                CharacterForm::Fullwidth => {
                                    let char_ =
                                        full_width_symbol_input(ev.ksym.to_unicode()).unwrap();
                                    if shared.com.is_empty() {
                                        shared.commit_buffer.clear();
                                        shared.commit_buffer.push(char_);
                                        return self.spin_commit();
                                    } else {
                                        shared.com.insert(Symbol::from(char_));
                                        return self.spin_absorb();
                                    }
                                }
                            }
                        }
                        self.spin_bell()
                    }
                    LanguageMode::English => {
                        if !ev.ksym.is_unicode() {
                            return self.spin_bell();
                        }
                        match shared.options.character_form {
                            CharacterForm::Halfwidth => {
                                if shared.com.is_empty() {
                                    // FIXME we should ignore these keys if pre-edit is empty
                                    shared.commit_buffer.clear();
                                    shared.commit_buffer.push(ev.ksym.to_unicode());
                                    self.spin_commit()
                                } else {
                                    shared.com.insert(Symbol::from(ev.ksym.to_unicode()));
                                    self.spin_absorb()
                                }
                            }
                            CharacterForm::Fullwidth => {
                                let char_ = full_width_symbol_input(ev.ksym.to_unicode()).unwrap();
                                if shared.com.is_empty() {
                                    shared.commit_buffer.clear();
                                    shared.commit_buffer.push(char_);
                                    self.spin_commit()
                                } else {
                                    shared.com.insert(Symbol::from(char_));
                                    self.spin_absorb()
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

impl EnteringSyllable {
    fn start_entering(&self) -> Transition {
        Transition::ToState(Box::new(Entering))
    }
    fn start_selecting(&self, editor: &mut SharedState) -> Transition {
        editor.syl.clear();
        match editor.com.symbol_for_select(editor.options.phrase_choice_rearward) {
            Some(symbol) => {
                if symbol.is_syllable() {
                    Transition::ToState(Box::new(Selecting::new_phrase(editor)))
                } else {
                    Transition::ToState(Box::new(Selecting::new_special_symbol(editor, symbol)))
                }
            }
            None => self.spin_ignore(),
        }
    }
    fn start_selecting_simple_engine(&self, editor: &mut SharedState) -> Transition {
        editor.syl.clear();
        Transition::ToState(Box::new(Selecting::new_phrase_for_simple_engine(editor)))
    }
}

impl State for EnteringSyllable {
    fn next(&mut self, shared: &mut SharedState, ev: KeyboardEvent) -> Transition {
        match ev.ksym {
            SYM_BACKSPACE => {
                shared.syl.remove_last();

                if !shared.syl.is_empty() {
                    self.spin_absorb()
                } else {
                    self.start_entering()
                }
            }
            SYM_CAPSLOCK => {
                shared.syl.clear();
                shared.switch_language_mode();
                self.start_entering()
            }
            SYM_ESC => {
                shared.syl.clear();
                if shared.options.esc_clear_all_buffer {
                    shared.com.clear();
                }
                self.start_entering()
            }
            _ => {
                let lookup_strategy = match shared.options.conversion_engine {
                    ConversionEngineKind::ChewingEngine | ConversionEngineKind::SimpleEngine => {
                        LookupStrategy::Standard
                    }
                    ConversionEngineKind::FuzzyChewingEngine => LookupStrategy::FuzzyPartialPrefix,
                };
                let key_behavior = match lookup_strategy {
                    LookupStrategy::FuzzyPartialPrefix => shared.syl.fuzzy_key_press(ev),
                    LookupStrategy::Standard => shared.syl.key_press(ev),
                };
                match key_behavior {
                    KeyBehavior::Absorb => self.spin_absorb(),
                    KeyBehavior::Fuzzy(syl) => {
                        if !shared.dict.lookup(&[syl], lookup_strategy).is_empty() {
                            shared.com.insert(Symbol::from(syl));
                        }
                        // With nothing typed after it, the syllable ended as
                        // on Commit, and Enter or punctuation is for the text.
                        if shared.syl.is_empty() {
                            self.start_entering()
                        } else {
                            self.spin_absorb()
                        }
                    }
                    KeyBehavior::Commit => {
                        if !shared
                            .dict
                            .lookup(&[shared.syl.read()], lookup_strategy)
                            .is_empty()
                        {
                            shared.com.insert(Symbol::from(shared.syl.read()));
                            shared.syl.clear();
                            if shared.options.conversion_engine
                                == ConversionEngineKind::SimpleEngine
                            {
                                self.start_selecting_simple_engine(shared)
                            } else {
                                self.start_entering()
                            }
                        } else {
                            shared.syl.clear();
                            self.start_entering()
                        }
                    }
                    _ => self.spin_bell(),
                }
            }
        }
    }
}

impl Selecting {
    fn new_phrase(editor: &mut SharedState) -> Self {
        editor.com.push_cursor();
        editor.com.move_cursor_to_select(editor.options.phrase_choice_rearward);

        let mut sel = PhraseSelector::new(
            !editor.options.phrase_choice_rearward,
            editor.options.conversion_engine,
            editor.com.to_composition(),
        );
        sel.init(editor.cursor(), &editor.dict);

        Selecting {
            page_no: 0,
            action: SelectingAction::Replace,
            sel: Selector::Phrase(sel),
        }
    }
    fn new_phrase_for_simple_engine(editor: &mut SharedState) -> Self {
        editor.com.push_cursor();
        // editor.com.clamp_cursor();

        let mut sel = PhraseSelector::new(
            false,
            editor.options.conversion_engine,
            editor.com.to_composition(),
        );
        sel.init_single_word(editor.cursor());

        Selecting {
            page_no: 0,
            action: SelectingAction::Replace,
            sel: Selector::Phrase(sel),
        }
    }
    fn new_symbol(editor: &mut SharedState) -> Self {
        Selecting {
            page_no: 0,
            action: SelectingAction::Insert,
            sel: Selector::Symbol(editor.sym_sel.clone()),
        }
    }
    fn new_special_symbol(editor: &mut SharedState, symbol: Symbol) -> Self {
        editor.com.push_cursor();
        editor.com.move_cursor_to_select(editor.options.phrase_choice_rearward);

        let sel = SpecialSymbolSelector::new(symbol);
        if sel.menu().is_empty() {
            // If there's no special symbol then fallback to dynamic symbol table
            let mut sel = Self::new_symbol(editor);
            sel.action = SelectingAction::Replace;
            sel
        } else {
            Selecting {
                page_no: 0,
                action: SelectingAction::Replace,
                sel: Selector::SpecialSymmbol(sel),
            }
        }
    }
    fn candidates(&self, editor: &SharedState) -> Vec<String> {
        let res = match &self.sel {
            Selector::Phrase(sel) => sel
                .candidates(editor)
                .into_iter()
                .filter_map(|wid| editor.string_table.get_text(wid))
                .map(|s| s.into())
                .collect(),
            Selector::Symbol(sel) => sel.menu(),
            Selector::SpecialSymmbol(sel) => sel.menu(),
        };
        debug!("show candidates: {res:?}");
        res
    }
    fn total_page(&self, editor: &SharedState) -> usize {
        self.candidates(editor)
            .len()
            .div_ceil(editor.options.candidates_per_page)
    }
    fn select(&mut self, editor: &mut SharedState, n: usize) -> Transition {
        let offset = self.page_no * editor.options.candidates_per_page + n;
        match self.sel {
            Selector::Phrase(ref sel) => {
                let candidates = sel.candidates(editor);
                match candidates.get(offset) {
                    Some(wid) => {
                        let selection = Selection {
                            start: sel.begin(),
                            end: sel.end(),
                            wid: *wid,
                        };
                        let len = selection.len();
                        let end = selection.end;
                        editor.com.select(selection);
                        debug!("Auto Shift {}", editor.options.auto_shift_cursor);
                        editor.com.pop_cursor();
                        if editor.options.phrase_choice_rearward {
                            // The cursor is after the phrase, as it was
                            // before choosing, unless it was at the beginning.
                            editor.com.move_cursor(end);
                        } else if editor.options.auto_shift_cursor {
                            editor.com.move_cursor_right(len);
                        }
                        self.start_entering()
                    }
                    None => self.spin_bell(),
                }
            }
            Selector::Symbol(ref mut sel) => match sel.select(offset) {
                Some(s) => {
                    match self.action {
                        SelectingAction::Insert => editor.com.insert(s),
                        SelectingAction::Replace => editor.com.replace(s),
                    }
                    editor.com.pop_cursor();
                    self.start_entering()
                }
                None => {
                    self.page_no = 0;
                    self.spin_absorb()
                }
            },
            Selector::SpecialSymmbol(ref sel) => match sel.select(offset) {
                Some(s) => {
                    match self.action {
                        SelectingAction::Insert => editor.com.insert(s),
                        SelectingAction::Replace => editor.com.replace(s),
                    }
                    editor.com.pop_cursor();
                    self.start_entering()
                }
                None => {
                    self.page_no = 0;
                    self.spin_absorb()
                }
            },
        }
    }
    fn start_entering(&self) -> Transition {
        Transition::ToState(Box::new(Entering))
    }
}

impl State for Selecting {
    fn next(&mut self, shared: &mut SharedState, ev: KeyboardEvent) -> Transition {
        if ev.is_state_on(KeyState::Control) || ev.is_state_on(KeyState::Shift) {
            return self.spin_bell();
        }

        match ev.ksym {
            SYM_BACKSPACE => {
                shared.cancel_selecting();
                self.start_entering()
            }
            SYM_CAPSLOCK => {
                shared.switch_language_mode();
                shared.cancel_selecting();
                self.start_entering()
            }
            SYM_UP => {
                shared.cancel_selecting();
                self.start_entering()
            }
            SYM_DOWN | SYM_SPACE => {
                if self.page_no + 1 < self.total_page(shared) {
                    self.page_no += 1;
                } else {
                    self.page_no = 0;
                    match &mut self.sel {
                        Selector::Phrase(sel) => {
                            sel.next(&shared.dict);
                        }
                        Selector::Symbol(_sel) => (),
                        Selector::SpecialSymmbol(_sel) => (),
                    }
                }
                self.spin_absorb()
            }
            SYM_LOWER_J => {
                if shared.com.is_empty() {
                    return self.spin_ignore();
                }
                let begin = match &self.sel {
                    Selector::Phrase(sel) => sel.begin(),
                    Selector::Symbol(_) => shared.com.cursor(),
                    Selector::SpecialSymmbol(_) => shared.com.cursor(),
                };
                shared.com.move_cursor(begin.saturating_sub(1));
                let sym = shared.com.symbol().expect("should have symbol");
                if sym.is_syllable() {
                    let mut sel = PhraseSelector::new(
                        !shared.options.phrase_choice_rearward,
                        shared.options.conversion_engine,
                        shared.com.to_composition(),
                    );
                    sel.init(shared.cursor(), &shared.dict);
                    self.sel = Selector::Phrase(sel);
                } else {
                    let sel = SpecialSymbolSelector::new(sym);
                    self.sel = Selector::SpecialSymmbol(sel);
                }
                self.spin_absorb()
            }
            SYM_LOWER_K => {
                if shared.com.is_empty() {
                    return self.spin_ignore();
                }
                let begin = match &self.sel {
                    Selector::Phrase(sel) => sel.begin(),
                    Selector::Symbol(_) => shared.com.cursor(),
                    Selector::SpecialSymmbol(_) => shared.com.cursor(),
                };
                shared.com.move_cursor(begin.saturating_add(1));
                shared.com.clamp_cursor();
                let sym = shared.com.symbol().expect("should have symbol");
                if sym.is_syllable() {
                    let mut sel = PhraseSelector::new(
                        !shared.options.phrase_choice_rearward,
                        shared.options.conversion_engine,
                        shared.com.to_composition(),
                    );
                    sel.init(shared.cursor(), &shared.dict);
                    self.sel = Selector::Phrase(sel);
                } else {
                    let sel = SpecialSymbolSelector::new(sym);
                    self.sel = Selector::SpecialSymmbol(sel);
                }
                self.spin_absorb()
            }
            SYM_LEFT | SYM_PAGEUP => {
                if self.page_no > 0 {
                    self.page_no -= 1;
                } else {
                    self.page_no = self.total_page(shared).saturating_sub(1);
                }
                self.spin_absorb()
            }
            SYM_RIGHT | SYM_PAGEDOWN => {
                if self.page_no + 1 < self.total_page(shared) {
                    self.page_no += 1;
                } else {
                    self.page_no = 0;
                }
                self.spin_absorb()
            }
            _ if ev.ksym.is_digit() => {
                let n = ev.ksym.to_digit().unwrap() as usize;
                let n = if n == 0 { 9 } else { n - 1 };
                self.select(shared, n)
            }
            SYM_ESC => {
                shared.cancel_selecting();
                shared.com.pop_cursor();
                if shared.options.conversion_engine == ConversionEngineKind::SimpleEngine {
                    shared.com.clear();
                }
                self.start_entering()
            }
            SYM_DELETE => {
                // NB: should be Ignore but return Absorb for backward compat
                self.spin_absorb()
            }
            _ => self.spin_bell(),
        }
    }
}

impl Highlighting {
    fn new(moving_cursor: usize) -> Self {
        Highlighting { moving_cursor }
    }
    fn start_entering(&self) -> Transition {
        Transition::ToState(Box::new(Entering))
    }
}

impl State for Highlighting {
    fn next(&mut self, shared: &mut SharedState, ev: KeyboardEvent) -> Transition {
        match ev.ksym {
            SYM_CAPSLOCK => {
                shared.switch_language_mode();
                self.start_entering()
            }
            SYM_LEFT if ev.is_state_on(KeyState::Shift) => {
                if self.moving_cursor != 0 {
                    self.moving_cursor -= 1;
                }
                self.spin_absorb()
            }
            SYM_RIGHT if ev.is_state_on(KeyState::Shift) => {
                if self.moving_cursor != shared.com.len() {
                    self.moving_cursor += 1;
                }
                self.spin_absorb()
            }
            SYM_RETURN => {
                let start = min(self.moving_cursor, shared.com.cursor());
                let end = max(self.moving_cursor, shared.com.cursor());
                shared.com.move_cursor(self.moving_cursor);
                let _ = shared.learn_phrase_in_range_notify(start, end);
                self.start_entering()
            }
            _ => self.start_entering(),
        }
    }
}

#[derive(Debug)]
pub struct EditorBuilder {
    string_table: StringTable,
    static_dict: StaticDict,
    rare_dict: StaticDict,
    user_dict: UserDict,
    history_dict: HistoryDict,
    polyphone_dict: UserDict,
    lm: StaticLm,
    abbrev: AbbrevTable,
    sym_sel: SymbolSelector,
    lookup_strategy: LookupStrategy,
}

impl EditorBuilder {
    pub fn new() -> Self {
        let string_table = StringTable::new();
        let user_dict = UserDict::new(string_table.clone());
        let history_dict = HistoryDict::new(string_table.clone());
        let polyphone_dict = UserDict::new(string_table.clone());

        Self {
            string_table,
            static_dict: StaticDict::new(),
            rare_dict: StaticDict::new(),
            user_dict,
            history_dict,
            polyphone_dict,
            lm: StaticLm::new(),
            abbrev: AbbrevTable::new(),
            sym_sel: SymbolSelector::default(),
            lookup_strategy: LookupStrategy::Standard,
        }
    }

    pub fn string_table(mut self, st: StringTable) -> Self {
        self.string_table = st;
        self
    }

    pub fn static_dict(mut self, d: StaticDict) -> Self {
        self.static_dict = d;
        self
    }

    pub fn rare_dict(mut self, d: StaticDict) -> Self {
        self.rare_dict = d;
        self
    }

    pub fn user_dict(mut self, d: UserDict) -> Self {
        self.user_dict = d;
        self
    }

    pub fn history_dict(mut self, d: HistoryDict) -> Self {
        self.history_dict = d;
        self
    }

    pub fn polyphone_dict(mut self, d: UserDict) -> Self {
        self.polyphone_dict = d;
        self
    }

    pub fn static_lm(mut self, lm: StaticLm) -> Self {
        self.lm = lm;
        self
    }

    pub fn lookup_strategy(mut self, s: LookupStrategy) -> Self {
        self.lookup_strategy = s;
        self
    }

    pub fn symbol_selector(mut self, sym_sel: SymbolSelector) -> Self {
        self.sym_sel = sym_sel;
        self
    }

    pub fn build(self) -> Editor {
        let dict = CompositeDict::new(
            self.static_dict.clone(),
            self.rare_dict.clone(),
            self.history_dict.clone(),
            self.user_dict.clone(),
            UserDict::new(self.string_table.clone()),
            self.polyphone_dict.clone(),
        );

        let word_lattice_builder = LatticeBuilder {
            dict: dict.clone(),
            lookup_strategy: self.lookup_strategy,
        };

        let decoder = Decoder {
            lm: self.lm,
            hist: self.history_dict.clone(),
            lambda: Decoder::LAMBDA,
        };
        let conversion_engine = Box::new(ChewingEngine {
            word_lattice_builder,
            decoder: decoder.clone(),
            string_table: self.string_table.clone(),
        });

        Editor::new(
            None,
            conversion_engine,
            self.string_table,
            dict,
            self.user_dict,
            self.history_dict,
            decoder,
            self.abbrev,
            self.sym_sel,
        )
    }
}

impl_context_error!(pub EditorError);
impl_context_error!(pub NewEditorError);

#[cfg(test)]
mod tests {
    use super::BasicEditor;
    use super::{collect_new_phrases, picked_words};
    use super::{StaticData, StaticFiles};
    use std::{
        hash::{DefaultHasher, Hash, Hasher},
        sync::Arc,
    };
    use crate::conversion::Selection;
    use crate::model::WordId;
    use crate::dictionary::LookupStrategy;
    use crate::dictionary::StringTable;
    use crate::dictionary::StringTableBuilder;
    use crate::editor::SymbolSelector;
    use crate::editor::{ConversionEngineKind, EditorBuilder, LanguageMode};
    use crate::lm::{LoadMode, StaticDictBuilder, StaticLm, StaticLmCompiler};
    use crate::user::{HistoryDict, UserDict};
    use crate::{
        conversion::{Interval, Symbol},
        editor::EditorKeyBehavior,
        input::{
            KeyboardEvent, keycode,
            keymap::{QWERTY_MAP, map_ascii},
            keysym,
        },
        syl,
        zhuyin::{Bopomofo as bpmf, Syllable},
    };

    const CAPSLOCK_EVENT: KeyboardEvent = KeyboardEvent::builder()
        .code(keycode::KEY_CAPSLOCK)
        .ksym(keysym::SYM_CAPSLOCK)
        .caps_lock_if(true)
        .build();

    #[test]
    fn editing_mode_input_bopomofo() {
        let mut editor = EditorBuilder::new().build();

        let ev = KeyboardEvent {
            code: keycode::KEY_H,
            ksym: keysym::SYM_LOWER_H,
            state: 0,
        };
        let key_behavior = editor.process_keyevent(ev);

        assert_eq!(EditorKeyBehavior::Absorb, key_behavior);
        assert_eq!(syl![bpmf::C], editor.syllable_buffer());

        let ev = KeyboardEvent {
            code: keycode::KEY_K,
            ksym: keysym::SYM_LOWER_K,
            state: 0,
        };
        let key_behavior = editor.process_keyevent(ev);

        assert_eq!(EditorKeyBehavior::Absorb, key_behavior);
        assert_eq!(syl![bpmf::C, bpmf::E], editor.syllable_buffer());
    }

    #[test]
    fn editing_mode_input_bopomofo_commit() {
        let mut builder = StringTableBuilder::new();
        builder.insert("冊");
        let string_table = builder.build();
        let mut dict_builder = StaticDictBuilder::new();
        dict_builder.insert(
            &[syl![bpmf::C, bpmf::E, bpmf::TONE4]],
            string_table.get_wid("冊").unwrap(),
        );
        let dict = dict_builder.build();
        let mut editor = EditorBuilder::new()
            .string_table(string_table)
            .static_dict(dict)
            .build();

        let keys = [b'h', b'k', b'4'];
        let key_behaviors: Vec<_> = keys
            .into_iter()
            .map(|key| map_ascii(&QWERTY_MAP, key))
            .map(|ev| editor.process_keyevent(ev))
            .collect();

        assert_eq!(
            vec![
                EditorKeyBehavior::Absorb,
                EditorKeyBehavior::Absorb,
                EditorKeyBehavior::Absorb
            ],
            key_behaviors
        );
        assert!(editor.syllable_buffer().is_empty());
        assert_eq!("冊", editor.display());
    }

    #[test]
    fn editing_mode_input_bopomofo_select() {
        let mut builder = StringTableBuilder::new();
        builder.insert("冊");
        builder.insert("測");
        let string_table = builder.build();
        let mut dict_builder = StaticDictBuilder::new();
        dict_builder.insert(
            &[syl![bpmf::C, bpmf::E, bpmf::TONE4]],
            string_table.get_wid("冊").unwrap(),
        );
        dict_builder.insert(
            &[syl![bpmf::C, bpmf::E, bpmf::TONE4]],
            string_table.get_wid("測").unwrap(),
        );
        let dict = dict_builder.build();
        let user_dict = UserDict::new(string_table.clone());
        user_dict.boost(&[syl![bpmf::C, bpmf::E, bpmf::TONE4]], "測");
        let mut editor = EditorBuilder::new()
            .string_table(string_table)
            .static_dict(dict)
            .user_dict(user_dict)
            .build();

        editor.set_editor_options(|opt| opt.sort_candidates_by_frequency = false);

        editor.process_keyevent(
            KeyboardEvent::builder()
                .code(keycode::KEY_H)
                .ksym(keysym::SYM_LOWER_H)
                .build(),
        );
        editor.process_keyevent(
            KeyboardEvent::builder()
                .code(keycode::KEY_K)
                .ksym(keysym::SYM_LOWER_H)
                .build(),
        );
        editor.process_keyevent(
            KeyboardEvent::builder()
                .code(keycode::KEY_4)
                .ksym(keysym::SYM_4)
                .build(),
        );
        editor.process_keyevent(
            KeyboardEvent::builder()
                .code(keycode::KEY_DOWN)
                .ksym(keysym::SYM_DOWN)
                .build(),
        );
        let candidates = editor
            .all_candidates()
            .expect("should be in selection mode");
        assert_eq!(vec!["冊", "測"], candidates);
    }

    #[test]
    fn rearward_choice_is_for_the_phrase_before_the_cursor() {
        let mut builder = StringTableBuilder::new();
        for word in ["冊", "測", "試", "是", "測試"] {
            builder.insert(word);
        }
        let string_table = builder.build();
        let ce4 = syl![bpmf::C, bpmf::E, bpmf::TONE4];
        let shi4 = syl![bpmf::SH, bpmf::TONE4];
        let mut dict_builder = StaticDictBuilder::new();
        for (syllables, word) in [
            (vec![ce4], "冊"),
            (vec![ce4], "測"),
            (vec![shi4], "試"),
            (vec![shi4], "是"),
            (vec![ce4, shi4], "測試"),
        ] {
            dict_builder.insert(&syllables, string_table.get_wid(word).unwrap());
        }
        let mut editor = EditorBuilder::new()
            .string_table(string_table)
            .static_dict(dict_builder.build())
            .build();
        editor.set_editor_options(|opt| opt.sort_candidates_by_frequency = false);
        let key = |code, ksym| KeyboardEvent::builder().code(code).ksym(ksym).build();
        let down = key(keycode::KEY_DOWN, keysym::SYM_DOWN);
        let left = key(keycode::KEY_LEFT, keysym::SYM_LEFT);
        // ㄘㄜˋㄕˋㄘㄜˋ
        for ascii in *b"hk4g4hk4" {
            editor.process_keyevent(map_ascii(&QWERTY_MAP, ascii));
        }

        // Forward, as Microsoft's: the phrase after the cursor, before the
        // last one.
        editor.process_keyevent(left);
        editor.process_keyevent(down);
        assert_eq!(vec!["冊", "測"], editor.all_candidates().unwrap());
        assert_eq!(2, editor.caret());
        editor.cancel_selecting().unwrap();

        editor.set_editor_options(|opt| opt.phrase_choice_rearward = true);
        // Rearward, as macOS's: the phrase before the cursor, which stays
        // after it while choosing and after it.
        editor.process_keyevent(down);
        assert_eq!(vec!["測試"], editor.all_candidates().unwrap());
        assert_eq!(2, editor.caret());
        editor.select(0).unwrap();
        assert_eq!(2, editor.cursor());
        // At the beginning, there is none before; the first one.
        editor.process_keyevent(key(keycode::KEY_HOME, keysym::SYM_HOME));
        editor.process_keyevent(down);
        assert_eq!(vec!["冊", "測"], editor.all_candidates().unwrap()[..2]);
        assert_eq!(1, editor.caret());
        editor.select(1).unwrap();
        assert_eq!(1, editor.cursor());
        // Cancelled, the cursor goes back where it was.
        editor.process_keyevent(key(keycode::KEY_END, keysym::SYM_END));
        editor.process_keyevent(down);
        assert_eq!(3, editor.caret());
        editor.process_keyevent(key(keycode::KEY_ESC, keysym::SYM_ESC));
        assert_eq!(3, editor.cursor());
    }

    /// One pick may be a slip, or a word wanted once: the default stays.
    /// Picked twice, the word comes first for its reading, but not before a
    /// phrase it would break.
    #[test]
    fn a_word_picked_twice_comes_first_but_keeps_phrases_whole() {
        let mut builder = StringTableBuilder::new();
        for word in ["冊", "測", "試", "是", "測試"] {
            builder.insert(word);
        }
        let string_table = builder.build();
        let ce4 = syl![bpmf::C, bpmf::E, bpmf::TONE4];
        let shi4 = syl![bpmf::SH, bpmf::TONE4];
        let mut dict_builder = StaticDictBuilder::new();
        let mut lm = StaticLmCompiler::new();
        let wid = |word| string_table.get_wid(word).unwrap();
        let words = [
            (vec![ce4], "測", -2.0),
            (vec![ce4], "冊", -4.0),
            (vec![shi4], "是", -2.0),
            (vec![shi4], "試", -3.0),
            (vec![ce4, shi4], "測試", -3.0),
        ];
        lm.reserve_unigrams(words.iter().map(|w| wid(w.1).0 as usize + 1).max().unwrap());
        for (syllables, word, log10_prob) in words {
            dict_builder.insert(&syllables, wid(word));
            lm.insert_unigram(wid(word), log10_prob);
        }
        let mut buf = vec![];
        lm.to_writer(&mut buf).unwrap();
        let mut editor = EditorBuilder::new()
            .string_table(string_table.clone())
            .static_dict(dict_builder.build())
            .static_lm(StaticLm::from_reader(buf.as_slice(), LoadMode::Eager).unwrap())
            .history_dict(HistoryDict::new(string_table))
            .build();
        editor.set_editor_options(|opt| opt.sort_candidates_by_frequency = true);
        let key = |code, ksym| KeyboardEvent::builder().code(code).ksym(ksym).build();
        let down = key(keycode::KEY_DOWN, keysym::SYM_DOWN);
        let enter = key(keycode::KEY_ENTER, keysym::SYM_RETURN);
        let type_ce4 = |editor: &mut super::Editor| {
            for ascii in *b"hk4" {
                editor.process_keyevent(map_ascii(&QWERTY_MAP, ascii));
            }
            editor.display()
        };
        let pick = |editor: &mut super::Editor, word: &str| {
            editor.process_keyevent(down);
            let candidates = editor.all_candidates().unwrap();
            let n = candidates.iter().position(|c| c == word).unwrap();
            editor.select(n).unwrap();
            editor.process_keyevent(enter);
        };

        assert_eq!("測", type_ce4(&mut editor));
        pick(&mut editor, "冊");
        assert_eq!("測", type_ce4(&mut editor));
        pick(&mut editor, "冊");
        assert_eq!("冊", type_ce4(&mut editor));
        editor.process_keyevent(down);
        assert_eq!("冊", editor.all_candidates().unwrap()[0]);
        editor.process_keyevent(key(keycode::KEY_ESC, keysym::SYM_ESC));
        editor.process_keyevent(enter);
        // ㄘㄜˋㄕˋ is still the phrase, not 冊 and a ㄕˋ.
        for ascii in *b"hk4g4" {
            editor.process_keyevent(map_ascii(&QWERTY_MAP, ascii));
        }
        assert_eq!("測試", editor.display());
    }

    // fb20261125a: 「我打ㄍㄨㄥ 都是先出現'紅'」. The language model counts a
    // character once however it is read, so 紅 brought ㄏㄨㄥˊ's count to
    // ㄍㄨㄥ, a reading it has in one old word, and came before 工. The first
    // character a syllable gives is how the user judges whether the input
    // method knows the language: one hardly ever read that way, every time,
    // reads as a broken dictionary, and typing more never corrects it.
    #[test]
    fn regression_fb20261125a_rare_reading_does_not_come_first() {
        let mut builder = StringTableBuilder::new();
        for word in ["紅", "工", "洪", "女", "女紅", "教", "交", "你"] {
            builder.insert(word);
        }
        let string_table = builder.build();
        let gong = syl![bpmf::G, bpmf::U, bpmf::ENG];
        let hong2 = syl![bpmf::H, bpmf::U, bpmf::ENG, bpmf::TONE2];
        let nv3 = syl![bpmf::N, bpmf::IU, bpmf::TONE3];
        let jiao1 = syl![bpmf::J, bpmf::I, bpmf::AU];
        let ni3 = syl![bpmf::N, bpmf::I, bpmf::TONE3];
        let mut dict_builder = StaticDictBuilder::new();
        let mut lm = StaticLmCompiler::new();
        let wid = |word| string_table.get_wid(word).unwrap();
        // As the shipped model has them: 紅 the likelier character.
        let words = [
            (vec![gong], "工", -3.8),
            (vec![gong], "紅", -3.5),
            (vec![hong2], "洪", -4.5),
            (vec![hong2], "紅", -3.5),
            (vec![nv3], "女", -3.0),
            (vec![nv3, gong], "女紅", -6.0),
            (vec![jiao1], "交", -3.6),
            (vec![jiao1], "教", -3.3),
            (vec![ni3], "你", -2.0),
        ];
        lm.reserve_unigrams(words.iter().map(|w| wid(w.1).0 as usize + 1).max().unwrap());
        for (syllables, word, log10_prob) in words {
            dict_builder.insert(&syllables, wid(word));
            lm.insert_unigram(wid(word), log10_prob);
        }
        lm.insert_bigram(wid("你"), wid("教"), -3.4);
        // With no word before, the decoder asks the model what follows word
        // 0, whichever that is: the shipped one has 與 and 的 there.
        assert_ne!(wid("你"), WordId(0), "紅 below must not follow 你");
        lm.insert_bigram(WordId(0), wid("紅"), -3.0);
        let mut buf = vec![];
        lm.to_writer(&mut buf).unwrap();
        let polyphones = "紅,ㄍㄨㄥ,-40\n紅,ㄏㄨㄥˊ,0\n教,ㄐㄧㄠ,-19\n";
        let mut editor = EditorBuilder::new()
            .string_table(string_table.clone())
            .static_dict(dict_builder.build())
            .static_lm(StaticLm::from_reader(buf.as_slice(), LoadMode::Eager).unwrap())
            .polyphone_dict(UserDict::from_reader(polyphones.as_bytes(), string_table.clone()).unwrap())
            .history_dict(HistoryDict::new(string_table))
            .build();
        editor.set_editor_options(|opt| opt.sort_candidates_by_frequency = true);
        let key = |code, ksym| KeyboardEvent::builder().code(code).ksym(ksym).build();
        let typed = |editor: &mut super::Editor, keys: &[u8]| {
            editor.clear();
            for &ascii in keys {
                editor.process_keyevent(map_ascii(&QWERTY_MAP, ascii));
            }
            editor.display()
        };

        assert_eq!("工", typed(&mut editor, b"ej/ "), "ㄍㄨㄥ alone");
        // Still offered, after the characters read ㄍㄨㄥ more often.
        editor.process_keyevent(key(keycode::KEY_DOWN, keysym::SYM_DOWN));
        assert_eq!(vec!["工", "紅"], editor.all_candidates().unwrap());
        // Its own reading keeps its place, and so does the word.
        assert_eq!("紅", typed(&mut editor, b"cj/6"), "ㄏㄨㄥˊ alone");
        assert_eq!("女紅", typed(&mut editor, b"sm3ej/ "), "ㄋㄩˇㄍㄨㄥ");
        // Only alone. 教 is counted ㄐㄧㄠ an eighth as often as ㄐㄧㄠˋ, in
        // 教育 and the like: as a verb of its own it is ㄐㄧㄠ, and a sentence
        // ranked by those counts would read 交你.
        assert_eq!("交", typed(&mut editor, b"rul "), "ㄐㄧㄠ alone");
        assert_eq!("教你", typed(&mut editor, b"rul su3"), "ㄐㄧㄠㄋㄧˇ");
        // What was just committed is before it more often than not, and
        // ㄍㄨㄥ is as alone after it: only a word running on from there
        // says otherwise.
        typed(&mut editor, b"su3");
        press(&mut editor, keycode::KEY_ENTER, keysym::SYM_RETURN);
        assert_eq!("工", type_ascii(&mut editor, b"ej/ "), "ㄍㄨㄥ after 你");
        typed(&mut editor, b"sm3");
        press(&mut editor, keycode::KEY_ENTER, keysym::SYM_RETURN);
        assert_eq!("紅", type_ascii(&mut editor, b"ej/ "), "ㄍㄨㄥ after 女");
        // What 你 says of 教 stands as counted: it is of 教 after 你, a word
        // of its own there, not of every 教 in 教育.
        typed(&mut editor, b"su3");
        press(&mut editor, keycode::KEY_ENTER, keysym::SYM_RETURN);
        assert_eq!("教", type_ascii(&mut editor, b"rul "), "ㄐㄧㄠ after 你");
    }

    /// 被 then 入 and 褥 under ㄖㄨˋ, 入 the likelier alone, with 被褥 a word.
    fn context_editor() -> super::Editor {
        let mut builder = StringTableBuilder::new();
        for word in ["被", "背", "入", "褥", "被褥"] {
            builder.insert(word);
        }
        let string_table = builder.build();
        let bei4 = syl![bpmf::B, bpmf::EI, bpmf::TONE4];
        let ru4 = syl![bpmf::R, bpmf::U, bpmf::TONE4];
        let mut dict_builder = StaticDictBuilder::new();
        let mut lm = StaticLmCompiler::new();
        let wid = |word| string_table.get_wid(word).unwrap();
        let words = [
            (vec![bei4], "被", -2.5),
            (vec![bei4], "背", -3.0),
            (vec![ru4], "入", -3.0),
            (vec![ru4], "褥", -5.5),
            (vec![bei4, ru4], "被褥", -5.5),
        ];
        lm.reserve_unigrams(words.iter().map(|w| wid(w.1).0 as usize + 1).max().unwrap());
        for (syllables, word, log10_prob) in words {
            dict_builder.insert(&syllables, wid(word));
            lm.insert_unigram(wid(word), log10_prob);
        }
        let mut buf = vec![];
        lm.to_writer(&mut buf).unwrap();
        EditorBuilder::new()
            .string_table(string_table.clone())
            .static_dict(dict_builder.build())
            .static_lm(StaticLm::from_reader(buf.as_slice(), LoadMode::Eager).unwrap())
            .history_dict(HistoryDict::new(string_table))
            .build()
    }

    fn type_ascii(editor: &mut super::Editor, keys: &[u8]) -> String {
        for &ascii in keys {
            editor.process_keyevent(map_ascii(&QWERTY_MAP, ascii));
        }
        editor.display()
    }

    fn press(editor: &mut super::Editor, code: keycode::Keycode, ksym: keysym::Keysym) {
        editor.process_keyevent(KeyboardEvent::builder().code(code).ksym(ksym).build());
    }

    #[test]
    fn converts_on_from_what_was_committed() {
        // Alone, ㄖㄨˋ is 入: what follows hangs on the context.
        let mut editor = context_editor();
        assert_eq!("入", type_ascii(&mut editor, b"bj4"));

        // 被 committed, then ㄖㄨˋ: 褥, as ㄅㄟˋㄖㄨˋ typed in one go is 被褥.
        let mut editor = context_editor();
        assert_eq!("被褥", type_ascii(&mut editor, b"1o4bj4"));
        let mut editor = context_editor();
        type_ascii(&mut editor, b"1o4");
        press(&mut editor, keycode::KEY_ENTER, keysym::SYM_RETURN);
        assert_eq!("被", editor.display_commit());
        assert_eq!("褥", type_ascii(&mut editor, b"bj4"));
        // Part of a word that began before the composition, 褥 is no word to
        // learn on its own.
        assert_eq!(
            vec![Interval {
                start: 0,
                end: 1,
                is_phrase: false,
                text: "褥".into()
            }],
            editor.intervals().collect::<Vec<_>>()
        );
        press(&mut editor, keycode::KEY_ENTER, keysym::SYM_RETURN);
        assert_eq!("褥", editor.display_commit());
    }

    #[test]
    fn context_must_read_as_committed() {
        // 背 committed: 被褥 doesn't fit it, so ㄖㄨˋ is 入 again.
        let mut editor = context_editor();
        type_ascii(&mut editor, b"1o4");
        press(&mut editor, keycode::KEY_DOWN, keysym::SYM_DOWN);
        let n = editor.all_candidates().unwrap().iter().position(|c| c == "背").unwrap();
        editor.select(n).unwrap();
        press(&mut editor, keycode::KEY_ENTER, keysym::SYM_RETURN);
        assert_eq!("背", editor.display_commit());
        assert_eq!("入", type_ascii(&mut editor, b"bj4"));
    }

    #[test]
    fn context_ends_where_other_text_comes() {
        let commit_bei = |editor: &mut super::Editor| {
            type_ascii(editor, b"1o4");
            press(editor, keycode::KEY_ENTER, keysym::SYM_RETURN);
        };
        // The frontend gave a key to the program, or the caret moved.
        let mut editor = context_editor();
        commit_bei(&mut editor);
        editor.forget_context();
        assert_eq!("入", type_ascii(&mut editor, b"bj4"));

        // A space typed after it goes between them.
        let mut editor = context_editor();
        commit_bei(&mut editor);
        press(&mut editor, keycode::KEY_SPACE, keysym::SYM_SPACE);
        assert_eq!(" ", editor.display_commit());
        assert_eq!("入", type_ascii(&mut editor, b"bj4"));

        // Clearing the editor starts over.
        let mut editor = context_editor();
        commit_bei(&mut editor);
        editor.clear();
        assert_eq!("入", type_ascii(&mut editor, b"bj4"));
    }

    #[test]
    fn editing_mode_input_bopomofo_select_sorted() {
        let mut builder = StringTableBuilder::new();
        builder.insert("冊");
        builder.insert("測");
        let string_table = builder.build();
        let mut dict_builder = StaticDictBuilder::new();
        dict_builder.insert(
            &[syl![bpmf::C, bpmf::E, bpmf::TONE4]],
            string_table.get_wid("冊").unwrap(),
        );
        dict_builder.insert(
            &[syl![bpmf::C, bpmf::E, bpmf::TONE4]],
            string_table.get_wid("測").unwrap(),
        );
        let dict = dict_builder.build();
        let user_dict = UserDict::new(string_table.clone());
        user_dict.boost(&[syl![bpmf::C, bpmf::E, bpmf::TONE4]], "測");
        let mut editor = EditorBuilder::new()
            .string_table(string_table)
            .static_dict(dict)
            .user_dict(user_dict)
            .build();

        editor.set_editor_options(|opt| opt.sort_candidates_by_frequency = true);

        editor.process_keyevent(
            KeyboardEvent::builder()
                .code(keycode::KEY_H)
                .ksym(keysym::SYM_LOWER_H)
                .build(),
        );
        editor.process_keyevent(
            KeyboardEvent::builder()
                .code(keycode::KEY_K)
                .ksym(keysym::SYM_LOWER_H)
                .build(),
        );
        editor.process_keyevent(
            KeyboardEvent::builder()
                .code(keycode::KEY_4)
                .ksym(keysym::SYM_4)
                .build(),
        );
        editor.process_keyevent(
            KeyboardEvent::builder()
                .code(keycode::KEY_DOWN)
                .ksym(keysym::SYM_DOWN)
                .build(),
        );
        let candidates = editor
            .all_candidates()
            .expect("should be in selection mode");
        assert_eq!(vec!["測", "冊"], candidates);
    }

    #[test]
    fn editing_mode_input_chinese_to_english_mode() {
        let mut builder = StringTableBuilder::new();
        builder.insert("冊");
        builder.insert("測");
        let string_table = builder.build();
        let mut dict_builder = StaticDictBuilder::new();
        dict_builder.insert(
            &[syl![bpmf::C, bpmf::E, bpmf::TONE4]],
            string_table.get_wid("冊").unwrap(),
        );
        let dict = dict_builder.build();
        let mut editor = EditorBuilder::new()
            .string_table(string_table)
            .static_dict(dict)
            .build();

        let keys = [
            map_ascii(&QWERTY_MAP, b'h'),
            map_ascii(&QWERTY_MAP, b'k'),
            map_ascii(&QWERTY_MAP, b'4'),
            // Toggle english mode
            CAPSLOCK_EVENT,
            map_ascii(&QWERTY_MAP, b'z'),
        ];

        let key_behaviors: Vec<_> = keys
            .iter()
            .map(|&key| editor.process_keyevent(key))
            .collect();

        assert_eq!(
            vec![
                EditorKeyBehavior::Absorb,
                EditorKeyBehavior::Absorb,
                EditorKeyBehavior::Absorb,
                EditorKeyBehavior::Absorb,
                EditorKeyBehavior::Absorb,
            ],
            key_behaviors
        );
        assert!(editor.syllable_buffer().is_empty());
        assert_eq!("冊z", editor.display());
    }

    #[test]
    fn editing_mode_input_english_to_chinese_mode() {
        let mut builder = StringTableBuilder::new();
        builder.insert("冊");
        builder.insert("測");
        let string_table = builder.build();
        let mut dict_builder = StaticDictBuilder::new();
        dict_builder.insert(
            &[syl![bpmf::C, bpmf::E, bpmf::TONE4]],
            string_table.get_wid("冊").unwrap(),
        );
        let dict = dict_builder.build();
        let mut editor = EditorBuilder::new()
            .string_table(string_table)
            .static_dict(dict)
            .build();

        let keys = [
            // Switch to english mode
            CAPSLOCK_EVENT,
            map_ascii(&QWERTY_MAP, b'x'),
        ];

        let key_behaviors: Vec<_> = keys
            .iter()
            .map(|&key| editor.process_keyevent(key))
            .collect();

        assert_eq!(
            vec![EditorKeyBehavior::Absorb, EditorKeyBehavior::Commit],
            key_behaviors
        );
        assert!(editor.syllable_buffer().is_empty());
        assert_eq!("x", editor.display_commit());

        let keys = [
            // Switch to chinese mode
            CAPSLOCK_EVENT,
            map_ascii(&QWERTY_MAP, b'h'),
            map_ascii(&QWERTY_MAP, b'k'),
            map_ascii(&QWERTY_MAP, b'4'),
        ];

        let key_behaviors: Vec<_> = keys
            .iter()
            .map(|&key| editor.process_keyevent(key))
            .collect();

        assert_eq!(
            vec![
                EditorKeyBehavior::Absorb,
                EditorKeyBehavior::Absorb,
                EditorKeyBehavior::Absorb,
                EditorKeyBehavior::Absorb,
            ],
            key_behaviors
        );
        assert!(editor.syllable_buffer().is_empty());
        assert_eq!("冊", editor.display());
    }

    #[test]
    fn editing_mode_input_switch_mode_behavior() {
        let mut editor = EditorBuilder::new().build();

        editor.set_editor_options(|opt| opt.language_mode = LanguageMode::English);

        editor.process_keyevent(map_ascii(&QWERTY_MAP, b'X'));

        editor.set_editor_options(|opt| opt.language_mode = LanguageMode::Chinese);

        assert_eq!(EditorKeyBehavior::Commit, editor.last_key_behavior());
        assert_eq!("X", editor.display_commit());
    }

    #[test]
    fn editing_chinese_mode_input_special_symbol() {
        let mut builder = StringTableBuilder::new();
        builder.insert("冊");
        let string_table = builder.build();
        let mut dict_builder = StaticDictBuilder::new();
        dict_builder.insert(
            &[syl![bpmf::C, bpmf::E, bpmf::TONE4]],
            string_table.get_wid("冊").unwrap(),
        );
        let dict = dict_builder.build();
        let mut editor = EditorBuilder::new()
            .string_table(string_table)
            .static_dict(dict)
            .build();

        let keys = [
            map_ascii(&QWERTY_MAP, b'!'),
            map_ascii(&QWERTY_MAP, b'h'),
            map_ascii(&QWERTY_MAP, b'k'),
            map_ascii(&QWERTY_MAP, b'4'),
            map_ascii(&QWERTY_MAP, b'<'),
        ];

        let key_behaviors: Vec<_> = keys
            .iter()
            .map(|&key| editor.process_keyevent(key))
            .collect();

        assert_eq!(
            vec![
                EditorKeyBehavior::Absorb,
                EditorKeyBehavior::Absorb,
                EditorKeyBehavior::Absorb,
                EditorKeyBehavior::Absorb,
                EditorKeyBehavior::Absorb,
            ],
            key_behaviors
        );
        assert!(editor.syllable_buffer().is_empty());
        assert_eq!("！冊，", editor.display());
    }

    #[test]
    fn editing_mode_input_full_shape_symbol() {
        let mut editor = EditorBuilder::new().build();

        editor.shared.switch_character_form();

        let steps = [
            (CAPSLOCK_EVENT, EditorKeyBehavior::Absorb, "", "", ""),
            (
                map_ascii(&QWERTY_MAP, b'0'),
                EditorKeyBehavior::Commit,
                "",
                "",
                "０",
            ),
            (
                map_ascii(&QWERTY_MAP, b'-'),
                EditorKeyBehavior::Commit,
                "",
                "",
                "－",
            ),
        ];

        for s in steps {
            let key = s.0;
            let kb = editor.process_keyevent(key);
            assert_eq!(s.1, kb);
            assert_eq!(s.2, editor.syllable_buffer().to_string());
            assert_eq!(s.3, editor.display());
            assert_eq!(s.4, editor.display_commit());
        }
    }

    #[test]
    fn editing_mode_open_empty_symbol_table_then_bell() {
        let mut editor = EditorBuilder::new().build();

        let ev = map_ascii(&QWERTY_MAP, b'`');
        let key_behavior = editor.process_keyevent(ev);

        assert_eq!(EditorKeyBehavior::Bell, key_behavior);
        assert_eq!(syl![], editor.syllable_buffer());
    }

    #[test]
    fn collect_new_phrases_with_no_break_word() {
        let intervals = [
            Interval {
                start: 0,
                end: 2,
                is_phrase: true,
                text: "今天".into(),
            },
            Interval {
                start: 2,
                end: 4,
                is_phrase: true,
                text: "天氣".into(),
            },
            Interval {
                start: 4,
                end: 6,
                is_phrase: true,
                text: "真好".into(),
            },
        ];
        let symbols = [
            Symbol::Syllable(syl![bpmf::J, bpmf::I, bpmf::EN]),
            Symbol::Syllable(syl![bpmf::T, bpmf::I, bpmf::AN]),
            Symbol::Syllable(syl![bpmf::T, bpmf::I, bpmf::AN]),
            Symbol::Syllable(syl![bpmf::Q, bpmf::I, bpmf::TONE4]),
            Symbol::Syllable(syl![bpmf::ZH, bpmf::EN]),
            Symbol::Syllable(syl![bpmf::H, bpmf::AU, bpmf::TONE3]),
        ];
        let phrases = collect_new_phrases(&intervals, &symbols);
        assert_eq!(
            vec![
                (
                    vec![
                        syl![bpmf::J, bpmf::I, bpmf::EN],
                        syl![bpmf::T, bpmf::I, bpmf::AN],
                    ],
                    "今天".to_string()
                ),
                (
                    vec![
                        syl![bpmf::T, bpmf::I, bpmf::AN],
                        syl![bpmf::Q, bpmf::I, bpmf::TONE4],
                    ],
                    "天氣".to_string()
                ),
                (
                    vec![
                        syl![bpmf::ZH, bpmf::EN],
                        syl![bpmf::H, bpmf::AU, bpmf::TONE3],
                    ],
                    "真好".to_string()
                ),
            ],
            phrases
        );
    }

    /// Picking 是 and then 時 says 是時 is a word; a default between picks
    /// is part of it, and the defaults around them are not.
    #[test]
    fn picked_words_join_single_characters_picked_in_a_run() {
        let interval = |start, text: &str| Interval {
            start,
            end: start + text.chars().count(),
            is_phrase: true,
            text: text.into(),
        };
        let pick = |start, end| Selection {
            start,
            end,
            wid: WordId(0),
        };
        let intervals = [
            interval(0, "我"),
            interval(1, "是"),
            interval(2, "的"),
            interval(3, "時"),
            interval(4, "候"),
            interval(5, "測試"),
        ];
        assert_eq!(
            picked_words(&intervals, &[pick(1, 2), pick(3, 4), pick(5, 7)]),
            [
                (1, 2, "是".into()),
                (3, 4, "時".into()),
                (5, 7, "測試".into()),
                (1, 4, "是的時".into())
            ]
        );
        // A single pick is only itself.
        assert_eq!(picked_words(&intervals, &[pick(3, 4)]), [(3, 4, "時".into())]);
    }

    #[test]
    fn collect_new_phrases_with_break_word() {
        let intervals = [
            Interval {
                start: 0,
                end: 2,
                is_phrase: true,
                text: "今天".into(),
            },
            Interval {
                start: 2,
                end: 3,
                is_phrase: true,
                text: "也".into(),
            },
            Interval {
                start: 3,
                end: 4,
                is_phrase: true,
                text: "是".into(),
            },
            Interval {
                start: 4,
                end: 7,
                is_phrase: true,
                text: "好天氣".into(),
            },
        ];
        let symbols = [
            Symbol::Syllable(syl![bpmf::J, bpmf::I, bpmf::EN]),
            Symbol::Syllable(syl![bpmf::T, bpmf::I, bpmf::AN]),
            Symbol::Syllable(syl![bpmf::I, bpmf::EH, bpmf::TONE3]),
            Symbol::Syllable(syl![bpmf::SH, bpmf::TONE4]),
            Symbol::Syllable(syl![bpmf::H, bpmf::AU, bpmf::TONE3]),
            Symbol::Syllable(syl![bpmf::T, bpmf::I, bpmf::AN]),
            Symbol::Syllable(syl![bpmf::Q, bpmf::I, bpmf::TONE4]),
        ];
        let phrases = collect_new_phrases(&intervals, &symbols);
        assert_eq!(
            vec![
                (
                    vec![
                        syl![bpmf::J, bpmf::I, bpmf::EN],
                        syl![bpmf::T, bpmf::I, bpmf::AN],
                    ],
                    "今天".to_string()
                ),
                (
                    vec![
                        syl![bpmf::H, bpmf::AU, bpmf::TONE3],
                        syl![bpmf::T, bpmf::I, bpmf::AN],
                        syl![bpmf::Q, bpmf::I, bpmf::TONE4],
                    ],
                    "好天氣".to_string()
                ),
                (
                    vec![
                        syl![bpmf::I, bpmf::EH, bpmf::TONE3],
                        syl![bpmf::SH, bpmf::TONE4]
                    ],
                    "也是".to_string()
                ),
            ],
            phrases
        );
    }

    /// U+E0100 is the first variation selector of an ideographic variation
    /// sequence, so 冊\u{E0100} is one character made of two codepoints.
    const IVS_CE: &str = "\u{518A}\u{E0100}";
    /// A family emoji, three emoji joined by zero width joiners.
    const ZWJ_FAMILY: &str = "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}";

    #[test]
    fn editing_mode_convert_multi_codepoint_character() {
        let mut builder = StringTableBuilder::new();
        builder.insert(IVS_CE);
        builder.insert("測");
        let string_table = builder.build();
        let mut dict_builder = StaticDictBuilder::new();
        dict_builder.insert(
            &[syl![bpmf::C, bpmf::E, bpmf::TONE4]],
            string_table.get_wid(IVS_CE).unwrap(),
        );
        let dict = dict_builder.build();
        let mut editor = EditorBuilder::new()
            .string_table(string_table)
            .static_dict(dict)
            .build();

        for key in [b'h', b'k', b'4'] {
            editor.process_keyevent(map_ascii(&QWERTY_MAP, key));
        }

        assert_eq!(IVS_CE, editor.display());
        assert_eq!(1, editor.len(), "the sequence occupies one buffer position");
    }

    #[test]
    fn editing_mode_input_multi_codepoint_symbol() {
        let table = format!("{ZWJ_FAMILY}\n\u{1F1F9}\u{1F1FC}\n");
        let sym_sel = SymbolSelector::new(table.as_bytes()).expect("should parse");

        let mut builder = StringTableBuilder::new();
        builder.insert(IVS_CE);
        builder.insert("測");
        let string_table = builder.build();
        let mut dict_builder = StaticDictBuilder::new();
        dict_builder.insert(
            &[syl![bpmf::C, bpmf::E, bpmf::TONE4]],
            string_table.get_wid(IVS_CE).unwrap(),
        );
        let dict = dict_builder.build();
        let mut editor = EditorBuilder::new()
            .string_table(string_table)
            .static_dict(dict)
            .symbol_selector(sym_sel)
            .build();

        for key in [b'`', b'1'] {
            editor.process_keyevent(map_ascii(&QWERTY_MAP, key));
        }

        assert_eq!(ZWJ_FAMILY, editor.display());
        assert_eq!(1, editor.len(), "the sequence occupies one buffer position");

        editor.process_keyevent(
            KeyboardEvent::builder()
                .code(keycode::KEY_BACKSPACE)
                .ksym(keysym::SYM_BACKSPACE)
                .build(),
        );

        assert_eq!("", editor.display(), "backspace removes the whole sequence");
    }

    #[test]
    fn cursor_treats_multi_codepoint_symbol_as_one_position() {
        let table = format!("{ZWJ_FAMILY}\n");
        let sym_sel = SymbolSelector::new(table.as_bytes()).expect("should parse");

        let mut builder = StringTableBuilder::new();
        builder.insert("冊");
        builder.insert("測");
        let string_table = builder.build();
        let mut dict_builder = StaticDictBuilder::new();
        dict_builder.insert(
            &[syl![bpmf::C, bpmf::E, bpmf::TONE4]],
            string_table.get_wid("冊").unwrap(),
        );
        let dict = dict_builder.build();
        let mut editor = EditorBuilder::new()
            .string_table(string_table)
            .static_dict(dict)
            .symbol_selector(sym_sel)
            .build();

        let arrow = |code, ksym| KeyboardEvent::builder().code(code).ksym(ksym).build();

        // The emoji from the symbol table, then a Chinese character
        for key in [b'`', b'1', b'h', b'k', b'4'] {
            editor.process_keyevent(map_ascii(&QWERTY_MAP, key));
        }
        assert_eq!(format!("{ZWJ_FAMILY}冊"), editor.display());
        assert_eq!(2, editor.len());
        assert_eq!(2, editor.cursor());

        // One press of Left steps over the whole emoji, not one codepoint
        editor.process_keyevent(arrow(keycode::KEY_LEFT, keysym::SYM_LEFT));
        assert_eq!(1, editor.cursor());
        editor.process_keyevent(arrow(keycode::KEY_LEFT, keysym::SYM_LEFT));
        assert_eq!(0, editor.cursor());

        editor.process_keyevent(arrow(keycode::KEY_RIGHT, keysym::SYM_RIGHT));
        assert_eq!(1, editor.cursor());

        // Delete at the start removes every codepoint of the emoji at once
        editor.process_keyevent(arrow(keycode::KEY_LEFT, keysym::SYM_LEFT));
        editor.process_keyevent(arrow(keycode::KEY_DELETE, keysym::SYM_DELETE));
        assert_eq!("冊", editor.display());
        assert_eq!(1, editor.len());
    }

    #[test]
    fn selecting_candidate_on_multi_codepoint_symbol_does_not_panic() {
        let table = format!("{ZWJ_FAMILY}\n");
        let sym_sel = SymbolSelector::new(table.as_bytes()).expect("should parse");

        let mut builder = StringTableBuilder::new();
        builder.insert("冊");
        builder.insert("測");
        let string_table = builder.build();
        let mut dict_builder = StaticDictBuilder::new();
        dict_builder.insert(
            &[syl![bpmf::C, bpmf::E, bpmf::TONE4]],
            string_table.get_wid("冊").unwrap(),
        );
        let dict = dict_builder.build();
        let mut editor = EditorBuilder::new()
            .string_table(string_table)
            .static_dict(dict)
            .symbol_selector(sym_sel)
            .build();

        // Insert the emoji from the symbol table, then ask for candidates on it
        for key in [b'`', b'1'] {
            editor.process_keyevent(map_ascii(&QWERTY_MAP, key));
        }
        assert_eq!(ZWJ_FAMILY, editor.display());

        editor.process_keyevent(
            KeyboardEvent::builder()
                .code(keycode::KEY_DOWN)
                .ksym(keysym::SYM_DOWN)
                .build(),
        );

        // No category holds an emoji sequence, so there are no candidates and
        // the buffer is left alone
        assert_eq!(ZWJ_FAMILY, editor.display());
    }

    #[test]
    fn learn_phrase_of_multi_codepoint_characters() {
        let st = StringTable::new();
        let mut editor = EditorBuilder::new().string_table(st.clone()).build();

        let syllables = [
            syl![bpmf::C, bpmf::E, bpmf::TONE4],
            syl![bpmf::SH, bpmf::TONE4],
        ];
        let phrase = format!("{IVS_CE}\u{8A66}");

        editor
            .learn_phrase(&syllables, &phrase)
            .expect("two characters should match two syllables");

        let learned = editor
            .user_dict()
            .lookup(&syllables, LookupStrategy::Standard);
        assert_eq!(
            vec![phrase.as_str()],
            learned
                .iter()
                .map(|it| st.get_text(it.0).unwrap())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn learn_phrase_rejects_wrong_character_count() {
        let mut editor = EditorBuilder::new().build();

        let syllables = [
            syl![bpmf::C, bpmf::E, bpmf::TONE4],
            syl![bpmf::SH, bpmf::TONE4],
        ];

        // Two codepoints but only one character, so it cannot match two
        // syllables
        assert!(editor.learn_phrase(&syllables, IVS_CE).is_err());
    }

    #[test]
    fn pinyin_learns_phrases_under_their_real_syllables() {
        let mut builder = StringTableBuilder::new();
        for word in ["中", "國", "鍋", "中國", "果"] {
            builder.insert(word);
        }
        let st = builder.build();
        let zhong = syl![bpmf::ZH, bpmf::U, bpmf::ENG];
        let guo = syl![bpmf::G, bpmf::U, bpmf::O];
        let guo2 = syl![bpmf::G, bpmf::U, bpmf::O, bpmf::TONE2];
        let mut dict_builder = StaticDictBuilder::new();
        dict_builder.insert(&[zhong], st.get_wid("中").unwrap());
        dict_builder.insert(&[guo2], st.get_wid("國").unwrap());
        dict_builder.insert(&[guo], st.get_wid("鍋").unwrap());
        dict_builder.insert(&[zhong, guo2], st.get_wid("中國").unwrap());
        let user_dict = UserDict::new(st.clone());
        let mut editor = EditorBuilder::new()
            .string_table(st.clone())
            .static_dict(dict_builder.build())
            .user_dict(user_dict.clone())
            .build();
        editor.set_editor_options(|opt| {
            opt.conversion_engine = ConversionEngineKind::FuzzyChewingEngine
        });
        let learned = |syllables: &[Syllable]| {
            user_dict
                .lookup(syllables, LookupStrategy::Standard)
                .into_iter()
                .map(|(wid, _)| st.get_text(wid).unwrap())
                .collect::<Vec<_>>()
        };

        // Pinyin has no tones, so zhongguo comes in as ㄓㄨㄥ ㄍㄨㄛ. Stored
        // so, 中國 would come up for zhuyin ㄓㄨㄥ ㄍㄨㄛ (中鍋), where tone
        // 1 has no mark.
        editor.learn_phrase(&[zhong, guo], "中國").unwrap();
        assert!(learned(&[zhong, guo]).is_empty());
        assert_eq!(learned(&[zhong, guo2]), ["中國"]);

        // Put together from single characters, each tells its own reading.
        editor.learn_phrase(&[zhong, guo], "中鍋").unwrap();
        assert_eq!(learned(&[zhong, guo]), ["中鍋"]);

        // No reading to store it under.
        assert!(editor.learn_phrase(&[zhong, guo], "中果").is_err());

        // Unlearning also drops what older versions stored as typed.
        user_dict.insert(&[zhong, guo], "中國");
        editor.unlearn_phrase(&[zhong, guo], "中國").unwrap();
        assert!(learned(&[zhong, guo2]).is_empty());
        assert_eq!(learned(&[zhong, guo]), ["中鍋"]);
    }

    #[test]
    fn zhuyin_initials_convert_and_commit_with_enter() {
        let mut builder = StringTableBuilder::new();
        for word in ["今", "天", "今天"] {
            builder.insert(word);
        }
        let st = builder.build();
        let jin = syl![bpmf::J, bpmf::I, bpmf::EN, bpmf::TONE1];
        let tian = syl![bpmf::T, bpmf::I, bpmf::AN, bpmf::TONE1];
        let mut dict_builder = StaticDictBuilder::new();
        dict_builder.insert(&[jin], st.get_wid("今").unwrap());
        dict_builder.insert(&[tian], st.get_wid("天").unwrap());
        dict_builder.insert(&[jin, tian], st.get_wid("今天").unwrap());
        let mut editor = EditorBuilder::new()
            .string_table(st)
            .static_dict(dict_builder.build())
            .build();
        editor.set_editor_options(|opt| {
            opt.conversion_engine = ConversionEngineKind::FuzzyChewingEngine
        });

        // ㄐㄊ, the last initial ended with Space.
        for key in *b"rw " {
            editor.process_keyevent(map_ascii(&QWERTY_MAP, key));
        }
        assert_eq!(editor.display(), "今天");
        // Left waiting for a syllable, chewing would ignore Enter.
        editor.process_keyevent(
            KeyboardEvent::builder()
                .code(keycode::KEY_ENTER)
                .ksym(keysym::SYM_RETURN)
                .build(),
        );
        assert_eq!(editor.display_commit(), "今天");
    }

    fn learned_editor(dir: &std::path::Path) -> super::Editor {
        let st = StringTableBuilder::new().build();
        let mut editor = EditorBuilder::new()
            .string_table(st.clone())
            .user_dict(UserDict::new(st))
            .build();
        editor.shared.user_datadir = Some(dir.to_path_buf());
        let ce = syl![bpmf::C, bpmf::E, bpmf::TONE4];
        let shi = syl![bpmf::SH, bpmf::TONE4];
        editor.learn_phrase(&[ce, shi], "測試").unwrap();
        editor
    }

    /// Every program types with its own copy: one that learned nothing since
    /// must not put its copy over what another wrote.
    #[test]
    fn flush_leaves_alone_a_dictionary_with_nothing_new() {
        let dir = tempfile::tempdir().unwrap();
        let mut editor = learned_editor(dir.path());
        let path = dir.path().join("user_dict.csv");
        editor.flush();
        assert!(std::fs::read_to_string(&path).unwrap().contains("測試"));

        std::fs::write(&path, "詞,ㄘˊ,0\n").unwrap();
        editor.flush();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "詞,ㄘˊ,0\n");

        let ci = syl![bpmf::C, bpmf::TONE2];
        editor.learn_phrase(&[ci], "詞").unwrap();
        editor.flush();
        assert!(std::fs::read_to_string(&path).unwrap().contains("測試"));
    }

    /// A program killed while writing leaves its temporary file, which may be
    /// longer than what comes next.
    #[test]
    fn flush_starts_over_a_temporary_file_left_behind() {
        let dir = tempfile::tempdir().unwrap();
        let editor = learned_editor(dir.path());
        let mut hasher = DefaultHasher::new();
        1.hash(&mut hasher);
        let temp = dir.path().join(format!("{:x}.tmp", hasher.finish()));
        std::fs::write(&temp, "舊,ㄐㄧㄡˋ,0\n".repeat(100)).unwrap();
        editor.flush();
        let written = std::fs::read_to_string(dir.path().join("user_dict.csv")).unwrap();
        assert!(written.contains("測試") && !written.contains("舊"), "{written}");
        assert!(!temp.exists());
    }

    /// Each window that gets the focus builds an editor; loading the
    /// dictionaries again took 160 ms of it.
    #[test]
    fn editors_of_a_program_share_the_dictionaries() {
        let dir = tempfile::tempdir().unwrap();
        let create = |name: &str| std::fs::File::create(dir.path().join(name)).unwrap();
        let mut words = StringTableBuilder::new();
        words.insert("測");
        words.to_writer(create("static_words.bin")).unwrap();
        let mut dict = StaticDictBuilder::new();
        dict.insert(&[syl![bpmf::C, bpmf::E, bpmf::TONE4]], WordId(0));
        dict.to_writer(create("static_dict.bin")).unwrap();
        dict.to_writer(create("rare_dict.bin")).unwrap();
        let mut lm = StaticLmCompiler::new();
        lm.reserve_unigrams(1);
        lm.insert_unigram(WordId(0), -1.0);
        lm.to_writer(create("static_lm.bin")).unwrap();

        let files = |lm: &str| StaticFiles {
            static_dict: dir.path().join("static_dict.bin"),
            rare_dict: dir.path().join("rare_dict.bin"),
            static_words: dir.path().join("static_words.bin"),
            static_lm: dir.path().join(lm),
            unihan_dict: None,
            polyphone_dict: None,
        };
        let first = StaticData::load(files("static_lm.bin")).unwrap();
        let second = StaticData::load(files("static_lm.bin")).unwrap();
        assert!(Arc::ptr_eq(&first, &second));

        lm.to_writer(create("other_lm.bin")).unwrap();
        let other = StaticData::load(files("other_lm.bin")).unwrap();
        assert!(!Arc::ptr_eq(&first, &other));
    }
}
