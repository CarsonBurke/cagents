//! Keys as the UI names them, the DOM's way, to the events CEF types with.
//!
//! The UI sends what a key means in the current layout, such as `"a"` or
//! `"ArrowLeft"`, and where it is, such as `"KeyA"`. CEF wants Chromium's
//! numeric DomKey and DomCode, a Windows virtual-key code, which pages read
//! as `keyCode` and Chromium matches editing shortcuts against, and the text
//! the key types, in a separate character event.

use std::{collections::HashMap, sync::OnceLock};

use cef_dll_sys::{cef_dom_code_t, cef_dom_key_t, cef_event_flags_t};

use crate::protocol::{KeyLocation, Modifiers, MouseButton};

/// Every name in a CEF enum, with its value.
macro_rules! table {
    ($enum:ident { $($name:ident)* }) => {
        &[$((stringify!($name), $enum::$name as u32)),*]
    };
}

/// Chromium's DomCode values, from the CEF headers the host links.
const CODES: &[(&str, u32)] = table!(cef_dom_code_t {
    CEF_DOM_CODE_HYPER CEF_DOM_CODE_SUPER CEF_DOM_CODE_FN_LOCK CEF_DOM_CODE_SUSPEND
    CEF_DOM_CODE_RESUME CEF_DOM_CODE_TURBO CEF_DOM_CODE_SLEEP CEF_DOM_CODE_WAKE_UP
    CEF_DOM_CODE_FN CEF_DOM_CODE_DO_NOT_DISTURB CEF_DOM_CODE_MICROPHONE_MUTE_TOGGLE
    CEF_DOM_CODE_ACCESSIBILITY CEF_DOM_CODE_DISPLAY_TOGGLE_INT_EXT CEF_DOM_CODE_USB_RESERVED
    CEF_DOM_CODE_USB_ERROR_ROLL_OVER CEF_DOM_CODE_USB_POST_FAIL CEF_DOM_CODE_USB_ERROR_UNDEFINED
    CEF_DOM_CODE_US_A CEF_DOM_CODE_US_B CEF_DOM_CODE_US_C CEF_DOM_CODE_US_D CEF_DOM_CODE_US_E
    CEF_DOM_CODE_US_F CEF_DOM_CODE_US_G CEF_DOM_CODE_US_H CEF_DOM_CODE_US_I CEF_DOM_CODE_US_J
    CEF_DOM_CODE_US_K CEF_DOM_CODE_US_L CEF_DOM_CODE_US_M CEF_DOM_CODE_US_N CEF_DOM_CODE_US_O
    CEF_DOM_CODE_US_P CEF_DOM_CODE_US_Q CEF_DOM_CODE_US_R CEF_DOM_CODE_US_S CEF_DOM_CODE_US_T
    CEF_DOM_CODE_US_U CEF_DOM_CODE_US_V CEF_DOM_CODE_US_W CEF_DOM_CODE_US_X CEF_DOM_CODE_US_Y
    CEF_DOM_CODE_US_Z CEF_DOM_CODE_DIGIT1 CEF_DOM_CODE_DIGIT2 CEF_DOM_CODE_DIGIT3
    CEF_DOM_CODE_DIGIT4 CEF_DOM_CODE_DIGIT5 CEF_DOM_CODE_DIGIT6 CEF_DOM_CODE_DIGIT7
    CEF_DOM_CODE_DIGIT8 CEF_DOM_CODE_DIGIT9 CEF_DOM_CODE_DIGIT0 CEF_DOM_CODE_ENTER
    CEF_DOM_CODE_ESCAPE CEF_DOM_CODE_BACKSPACE CEF_DOM_CODE_TAB CEF_DOM_CODE_SPACE
    CEF_DOM_CODE_MINUS CEF_DOM_CODE_EQUAL CEF_DOM_CODE_BRACKET_LEFT CEF_DOM_CODE_BRACKET_RIGHT
    CEF_DOM_CODE_BACKSLASH CEF_DOM_CODE_SEMICOLON CEF_DOM_CODE_QUOTE CEF_DOM_CODE_BACKQUOTE
    CEF_DOM_CODE_COMMA CEF_DOM_CODE_PERIOD CEF_DOM_CODE_SLASH CEF_DOM_CODE_CAPS_LOCK
    CEF_DOM_CODE_F1 CEF_DOM_CODE_F2 CEF_DOM_CODE_F3 CEF_DOM_CODE_F4 CEF_DOM_CODE_F5
    CEF_DOM_CODE_F6 CEF_DOM_CODE_F7 CEF_DOM_CODE_F8 CEF_DOM_CODE_F9 CEF_DOM_CODE_F10
    CEF_DOM_CODE_F11 CEF_DOM_CODE_F12 CEF_DOM_CODE_PRINT_SCREEN CEF_DOM_CODE_SCROLL_LOCK
    CEF_DOM_CODE_PAUSE CEF_DOM_CODE_INSERT CEF_DOM_CODE_HOME CEF_DOM_CODE_PAGE_UP
    CEF_DOM_CODE_DEL CEF_DOM_CODE_END CEF_DOM_CODE_PAGE_DOWN CEF_DOM_CODE_ARROW_RIGHT
    CEF_DOM_CODE_ARROW_LEFT CEF_DOM_CODE_ARROW_DOWN CEF_DOM_CODE_ARROW_UP CEF_DOM_CODE_NUM_LOCK
    CEF_DOM_CODE_NUMPAD_DIVIDE CEF_DOM_CODE_NUMPAD_MULTIPLY CEF_DOM_CODE_NUMPAD_SUBTRACT
    CEF_DOM_CODE_NUMPAD_ADD CEF_DOM_CODE_NUMPAD_ENTER CEF_DOM_CODE_NUMPAD1 CEF_DOM_CODE_NUMPAD2
    CEF_DOM_CODE_NUMPAD3 CEF_DOM_CODE_NUMPAD4 CEF_DOM_CODE_NUMPAD5 CEF_DOM_CODE_NUMPAD6
    CEF_DOM_CODE_NUMPAD7 CEF_DOM_CODE_NUMPAD8 CEF_DOM_CODE_NUMPAD9 CEF_DOM_CODE_NUMPAD0
    CEF_DOM_CODE_NUMPAD_DECIMAL CEF_DOM_CODE_INTL_BACKSLASH CEF_DOM_CODE_CONTEXT_MENU
    CEF_DOM_CODE_POWER CEF_DOM_CODE_NUMPAD_EQUAL CEF_DOM_CODE_F13 CEF_DOM_CODE_F14
    CEF_DOM_CODE_F15 CEF_DOM_CODE_F16 CEF_DOM_CODE_F17 CEF_DOM_CODE_F18 CEF_DOM_CODE_F19
    CEF_DOM_CODE_F20 CEF_DOM_CODE_F21 CEF_DOM_CODE_F22 CEF_DOM_CODE_F23 CEF_DOM_CODE_F24
    CEF_DOM_CODE_OPEN CEF_DOM_CODE_HELP CEF_DOM_CODE_SELECT CEF_DOM_CODE_AGAIN
    CEF_DOM_CODE_UNDO CEF_DOM_CODE_CUT CEF_DOM_CODE_COPY CEF_DOM_CODE_PASTE
    CEF_DOM_CODE_FIND CEF_DOM_CODE_VOLUME_MUTE CEF_DOM_CODE_VOLUME_UP CEF_DOM_CODE_VOLUME_DOWN
    CEF_DOM_CODE_NUMPAD_COMMA CEF_DOM_CODE_INTL_RO CEF_DOM_CODE_KANA_MODE CEF_DOM_CODE_INTL_YEN
    CEF_DOM_CODE_CONVERT CEF_DOM_CODE_NON_CONVERT CEF_DOM_CODE_LANG1 CEF_DOM_CODE_LANG2
    CEF_DOM_CODE_LANG3 CEF_DOM_CODE_LANG4 CEF_DOM_CODE_LANG5 CEF_DOM_CODE_ABORT
    CEF_DOM_CODE_PROPS CEF_DOM_CODE_NUMPAD_PAREN_LEFT CEF_DOM_CODE_NUMPAD_PAREN_RIGHT
    CEF_DOM_CODE_NUMPAD_BACKSPACE CEF_DOM_CODE_NUMPAD_MEMORY_STORE
    CEF_DOM_CODE_NUMPAD_MEMORY_RECALL CEF_DOM_CODE_NUMPAD_MEMORY_CLEAR
    CEF_DOM_CODE_NUMPAD_MEMORY_ADD CEF_DOM_CODE_NUMPAD_MEMORY_SUBTRACT
    CEF_DOM_CODE_NUMPAD_SIGN_CHANGE CEF_DOM_CODE_NUMPAD_CLEAR CEF_DOM_CODE_NUMPAD_CLEAR_ENTRY
    CEF_DOM_CODE_CONTROL_LEFT CEF_DOM_CODE_SHIFT_LEFT CEF_DOM_CODE_ALT_LEFT
    CEF_DOM_CODE_META_LEFT CEF_DOM_CODE_CONTROL_RIGHT CEF_DOM_CODE_SHIFT_RIGHT
    CEF_DOM_CODE_ALT_RIGHT CEF_DOM_CODE_META_RIGHT CEF_DOM_CODE_INFO
    CEF_DOM_CODE_CLOSED_CAPTION_TOGGLE CEF_DOM_CODE_BRIGHTNESS_UP CEF_DOM_CODE_BRIGHTNESS_DOWN
    CEF_DOM_CODE_BRIGHTNESS_TOGGLE CEF_DOM_CODE_BRIGHTNESS_MINIMIUM
    CEF_DOM_CODE_BRIGHTNESS_MAXIMUM CEF_DOM_CODE_BRIGHTNESS_AUTO
    CEF_DOM_CODE_CAMERA_ACCESS_TOGGLE CEF_DOM_CODE_KBD_ILLUM_UP CEF_DOM_CODE_KBD_ILLUM_DOWN
    CEF_DOM_CODE_KEYBOARD_BACKLIGHT_TOGGLE CEF_DOM_CODE_MEDIA_LAST CEF_DOM_CODE_LAUNCH_PHONE
    CEF_DOM_CODE_PROGRAM_GUIDE CEF_DOM_CODE_EXIT CEF_DOM_CODE_CHANNEL_UP
    CEF_DOM_CODE_CHANNEL_DOWN CEF_DOM_CODE_MEDIA_PLAY CEF_DOM_CODE_MEDIA_PAUSE
    CEF_DOM_CODE_MEDIA_RECORD CEF_DOM_CODE_MEDIA_FAST_FORWARD CEF_DOM_CODE_MEDIA_REWIND
    CEF_DOM_CODE_MEDIA_TRACK_NEXT CEF_DOM_CODE_MEDIA_TRACK_PREVIOUS CEF_DOM_CODE_MEDIA_STOP
    CEF_DOM_CODE_EJECT CEF_DOM_CODE_MEDIA_PLAY_PAUSE CEF_DOM_CODE_SPEECH_INPUT_TOGGLE
    CEF_DOM_CODE_DICTATE CEF_DOM_CODE_EMOJI_PICKER CEF_DOM_CODE_BASS_BOOST
    CEF_DOM_CODE_MEDIA_SELECT CEF_DOM_CODE_LAUNCH_WORD_PROCESSOR CEF_DOM_CODE_LAUNCH_SPREADSHEET
    CEF_DOM_CODE_LAUNCH_MAIL CEF_DOM_CODE_LAUNCH_CONTACTS CEF_DOM_CODE_LAUNCH_CALENDAR
    CEF_DOM_CODE_LAUNCH_APP2 CEF_DOM_CODE_LAUNCH_APP1 CEF_DOM_CODE_LAUNCH_INTERNET_BROWSER
    CEF_DOM_CODE_LOG_OFF CEF_DOM_CODE_LOCK_SCREEN CEF_DOM_CODE_LAUNCH_CONTROL_PANEL
    CEF_DOM_CODE_SELECT_TASK CEF_DOM_CODE_LAUNCH_DOCUMENTS CEF_DOM_CODE_SPELL_CHECK
    CEF_DOM_CODE_LAUNCH_KEYBOARD_LAYOUT CEF_DOM_CODE_LAUNCH_SCREEN_SAVER
    CEF_DOM_CODE_LAUNCH_ASSISTANT CEF_DOM_CODE_LAUNCH_AUDIO_BROWSER CEF_DOM_CODE_NEW
    CEF_DOM_CODE_CLOSE CEF_DOM_CODE_SAVE CEF_DOM_CODE_PRINT CEF_DOM_CODE_BROWSER_SEARCH
    CEF_DOM_CODE_BROWSER_HOME CEF_DOM_CODE_BROWSER_BACK CEF_DOM_CODE_BROWSER_FORWARD
    CEF_DOM_CODE_BROWSER_STOP CEF_DOM_CODE_BROWSER_REFRESH CEF_DOM_CODE_BROWSER_FAVORITES
    CEF_DOM_CODE_ZOOM_IN CEF_DOM_CODE_ZOOM_OUT CEF_DOM_CODE_ZOOM_TOGGLE CEF_DOM_CODE_REDO
    CEF_DOM_CODE_MAIL_REPLY CEF_DOM_CODE_MAIL_FORWARD CEF_DOM_CODE_MAIL_SEND
    CEF_DOM_CODE_KEYBOARD_LAYOUT_SELECT CEF_DOM_CODE_SHOW_ALL_WINDOWS
    CEF_DOM_CODE_ALL_APPLICATIONS CEF_DOM_CODE_PRIVACY_SCREEN_TOGGLE
});

/// Chromium's named DomKey values.
const KEYS: &[(&str, u32)] = table!(cef_dom_key_t {
    CEF_DOM_KEY_BACKSPACE CEF_DOM_KEY_TAB CEF_DOM_KEY_ENTER CEF_DOM_KEY_ESCAPE CEF_DOM_KEY_DEL
    CEF_DOM_KEY_UNIDENTIFIED CEF_DOM_KEY_ACCEL CEF_DOM_KEY_ALT CEF_DOM_KEY_ALT_GRAPH
    CEF_DOM_KEY_CAPS_LOCK CEF_DOM_KEY_CONTROL CEF_DOM_KEY_FN CEF_DOM_KEY_FN_LOCK
    CEF_DOM_KEY_HYPER CEF_DOM_KEY_META CEF_DOM_KEY_NUM_LOCK CEF_DOM_KEY_SCROLL_LOCK
    CEF_DOM_KEY_SHIFT CEF_DOM_KEY_SUPER CEF_DOM_KEY_SYMBOL CEF_DOM_KEY_SYMBOL_LOCK
    CEF_DOM_KEY_SHIFT_LEVEL5 CEF_DOM_KEY_ALT_GRAPH_LATCH CEF_DOM_KEY_ARROW_DOWN
    CEF_DOM_KEY_ARROW_LEFT CEF_DOM_KEY_ARROW_RIGHT CEF_DOM_KEY_ARROW_UP CEF_DOM_KEY_END
    CEF_DOM_KEY_HOME CEF_DOM_KEY_PAGE_DOWN CEF_DOM_KEY_PAGE_UP CEF_DOM_KEY_CLEAR
    CEF_DOM_KEY_COPY CEF_DOM_KEY_CR_SEL CEF_DOM_KEY_CUT CEF_DOM_KEY_ERASE_EOF CEF_DOM_KEY_EX_SEL
    CEF_DOM_KEY_INSERT CEF_DOM_KEY_PASTE CEF_DOM_KEY_REDO CEF_DOM_KEY_UNDO CEF_DOM_KEY_ACCEPT
    CEF_DOM_KEY_AGAIN CEF_DOM_KEY_ATTN CEF_DOM_KEY_CANCEL CEF_DOM_KEY_CONTEXT_MENU
    CEF_DOM_KEY_EXECUTE CEF_DOM_KEY_FIND CEF_DOM_KEY_HELP CEF_DOM_KEY_PAUSE CEF_DOM_KEY_PLAY
    CEF_DOM_KEY_PROPS CEF_DOM_KEY_SELECT CEF_DOM_KEY_ZOOM_IN CEF_DOM_KEY_ZOOM_OUT
    CEF_DOM_KEY_BRIGHTNESS_DOWN CEF_DOM_KEY_BRIGHTNESS_UP CEF_DOM_KEY_EJECT
    CEF_DOM_KEY_LOG_OFF CEF_DOM_KEY_POWER CEF_DOM_KEY_POWER_OFF CEF_DOM_KEY_PRINT_SCREEN
    CEF_DOM_KEY_HIBERNATE CEF_DOM_KEY_STANDBY CEF_DOM_KEY_WAKE_UP CEF_DOM_KEY_ALL_CANDIDATES
    CEF_DOM_KEY_ALPHANUMERIC CEF_DOM_KEY_CODE_INPUT CEF_DOM_KEY_COMPOSE CEF_DOM_KEY_CONVERT
    CEF_DOM_KEY_FINAL_MODE CEF_DOM_KEY_GROUP_FIRST CEF_DOM_KEY_GROUP_LAST CEF_DOM_KEY_GROUP_NEXT
    CEF_DOM_KEY_GROUP_PREVIOUS CEF_DOM_KEY_MODE_CHANGE CEF_DOM_KEY_NEXT_CANDIDATE
    CEF_DOM_KEY_NON_CONVERT CEF_DOM_KEY_PREVIOUS_CANDIDATE CEF_DOM_KEY_PROCESS
    CEF_DOM_KEY_SINGLE_CANDIDATE CEF_DOM_KEY_HANGUL_MODE CEF_DOM_KEY_HANJA_MODE
    CEF_DOM_KEY_JUNJA_MODE CEF_DOM_KEY_EISU CEF_DOM_KEY_HANKAKU CEF_DOM_KEY_HIRAGANA
    CEF_DOM_KEY_HIRAGANA_KATAKANA CEF_DOM_KEY_KANA_MODE CEF_DOM_KEY_KANJI_MODE
    CEF_DOM_KEY_KATAKANA CEF_DOM_KEY_ROMAJI CEF_DOM_KEY_ZENKAKU CEF_DOM_KEY_ZENKAKU_HANKAKU
    CEF_DOM_KEY_F1 CEF_DOM_KEY_F2 CEF_DOM_KEY_F3 CEF_DOM_KEY_F4 CEF_DOM_KEY_F5
    CEF_DOM_KEY_F6 CEF_DOM_KEY_F7 CEF_DOM_KEY_F8 CEF_DOM_KEY_F9 CEF_DOM_KEY_F10
    CEF_DOM_KEY_F11 CEF_DOM_KEY_F12 CEF_DOM_KEY_F13 CEF_DOM_KEY_F14 CEF_DOM_KEY_F15
    CEF_DOM_KEY_F16 CEF_DOM_KEY_F17 CEF_DOM_KEY_F18 CEF_DOM_KEY_F19 CEF_DOM_KEY_F20
    CEF_DOM_KEY_F21 CEF_DOM_KEY_F22 CEF_DOM_KEY_F23 CEF_DOM_KEY_F24 CEF_DOM_KEY_SOFT1
    CEF_DOM_KEY_SOFT2 CEF_DOM_KEY_SOFT3 CEF_DOM_KEY_SOFT4 CEF_DOM_KEY_SOFT5 CEF_DOM_KEY_SOFT6
    CEF_DOM_KEY_SOFT7 CEF_DOM_KEY_SOFT8 CEF_DOM_KEY_CHANNEL_DOWN CEF_DOM_KEY_CHANNEL_UP
    CEF_DOM_KEY_CLOSE CEF_DOM_KEY_MAIL_FORWARD CEF_DOM_KEY_MAIL_REPLY CEF_DOM_KEY_MAIL_SEND
    CEF_DOM_KEY_MEDIA_CLOSE CEF_DOM_KEY_MEDIA_FAST_FORWARD CEF_DOM_KEY_MEDIA_PAUSE
    CEF_DOM_KEY_MEDIA_PLAY CEF_DOM_KEY_MEDIA_PLAY_PAUSE CEF_DOM_KEY_MEDIA_RECORD
    CEF_DOM_KEY_MEDIA_REWIND CEF_DOM_KEY_MEDIA_STOP CEF_DOM_KEY_MEDIA_TRACK_NEXT
    CEF_DOM_KEY_MEDIA_TRACK_PREVIOUS CEF_DOM_KEY_NEW CEF_DOM_KEY_OPEN
    CEF_DOM_KEY_PRINT CEF_DOM_KEY_SAVE CEF_DOM_KEY_SPELL_CHECK CEF_DOM_KEY_KEY11
    CEF_DOM_KEY_KEY12 CEF_DOM_KEY_AUDIO_BALANCE_LEFT CEF_DOM_KEY_AUDIO_BALANCE_RIGHT
    CEF_DOM_KEY_AUDIO_BASS_BOOST_DOWN CEF_DOM_KEY_AUDIO_BASS_BOOST_TOGGLE
    CEF_DOM_KEY_AUDIO_BASS_BOOST_UP CEF_DOM_KEY_AUDIO_FADER_FRONT
    CEF_DOM_KEY_AUDIO_FADER_REAR CEF_DOM_KEY_AUDIO_SURROUND_MODE_NEXT
    CEF_DOM_KEY_AUDIO_TREBLE_DOWN CEF_DOM_KEY_AUDIO_TREBLE_UP CEF_DOM_KEY_AUDIO_VOLUME_DOWN
    CEF_DOM_KEY_AUDIO_VOLUME_UP CEF_DOM_KEY_AUDIO_VOLUME_MUTE CEF_DOM_KEY_MICROPHONE_TOGGLE
    CEF_DOM_KEY_MICROPHONE_VOLUME_DOWN CEF_DOM_KEY_MICROPHONE_VOLUME_UP
    CEF_DOM_KEY_MICROPHONE_VOLUME_MUTE CEF_DOM_KEY_SPEECH_CORRECTION_LIST
    CEF_DOM_KEY_SPEECH_INPUT_TOGGLE CEF_DOM_KEY_LAUNCH_MY_COMPUTER
    CEF_DOM_KEY_LAUNCH_CALCULATOR CEF_DOM_KEY_LAUNCH_CALENDAR CEF_DOM_KEY_LAUNCH_CONTACTS
    CEF_DOM_KEY_LAUNCH_MAIL CEF_DOM_KEY_LAUNCH_MEDIA_PLAYER CEF_DOM_KEY_LAUNCH_MUSIC_PLAYER
    CEF_DOM_KEY_LAUNCH_PHONE CEF_DOM_KEY_LAUNCH_SCREEN_SAVER CEF_DOM_KEY_LAUNCH_SPREADSHEET
    CEF_DOM_KEY_LAUNCH_WEB_BROWSER CEF_DOM_KEY_LAUNCH_WEB_CAM CEF_DOM_KEY_LAUNCH_WORD_PROCESSOR
    CEF_DOM_KEY_LAUNCH_ASSISTANT CEF_DOM_KEY_LAUNCH_CONTROL_PANEL CEF_DOM_KEY_BROWSER_BACK
    CEF_DOM_KEY_BROWSER_FAVORITES CEF_DOM_KEY_BROWSER_FORWARD CEF_DOM_KEY_BROWSER_HOME
    CEF_DOM_KEY_BROWSER_REFRESH CEF_DOM_KEY_BROWSER_SEARCH CEF_DOM_KEY_BROWSER_STOP
    CEF_DOM_KEY_APP_SWITCH CEF_DOM_KEY_CALL CEF_DOM_KEY_CAMERA CEF_DOM_KEY_CAMERA_FOCUS
    CEF_DOM_KEY_END_CALL CEF_DOM_KEY_GO_BACK CEF_DOM_KEY_GO_HOME CEF_DOM_KEY_HEADSET_HOOK
    CEF_DOM_KEY_LAST_NUMBER_REDIAL CEF_DOM_KEY_NOTIFICATION CEF_DOM_KEY_MANNER_MODE
    CEF_DOM_KEY_VOICE_DIAL CEF_DOM_KEY_TV CEF_DOM_KEY_TV_3D_MODE CEF_DOM_KEY_TV_ANTENNA_CABLE
    CEF_DOM_KEY_TV_AUDIO_DESCRIPTION CEF_DOM_KEY_TV_AUDIO_DESCRIPTION_MIX_DOWN
    CEF_DOM_KEY_TV_AUDIO_DESCRIPTION_MIX_UP CEF_DOM_KEY_TV_CONTENTS_MENU
    CEF_DOM_KEY_TV_DATA_SERVICE CEF_DOM_KEY_TV_INPUT CEF_DOM_KEY_TV_INPUT_COMPONENT1
    CEF_DOM_KEY_TV_INPUT_COMPONENT2 CEF_DOM_KEY_TV_INPUT_COMPOSITE1
    CEF_DOM_KEY_TV_INPUT_COMPOSITE2 CEF_DOM_KEY_TV_INPUT_HDMI1 CEF_DOM_KEY_TV_INPUT_HDMI2
    CEF_DOM_KEY_TV_INPUT_HDMI3 CEF_DOM_KEY_TV_INPUT_HDMI4 CEF_DOM_KEY_TV_INPUT_VGA1
    CEF_DOM_KEY_TV_MEDIA_CONTEXT CEF_DOM_KEY_TV_NETWORK CEF_DOM_KEY_TV_NUMBER_ENTRY
    CEF_DOM_KEY_TV_POWER CEF_DOM_KEY_TV_RADIO_SERVICE CEF_DOM_KEY_TV_SATELLITE
    CEF_DOM_KEY_TV_SATELLITE_BS CEF_DOM_KEY_TV_SATELLITE_CS CEF_DOM_KEY_TV_SATELLITE_TOGGLE
    CEF_DOM_KEY_TV_TERRESTRIAL_ANALOG CEF_DOM_KEY_TV_TERRESTRIAL_DIGITAL
    CEF_DOM_KEY_TV_TIMER CEF_DOM_KEY_AVR_INPUT CEF_DOM_KEY_AVR_POWER
    CEF_DOM_KEY_COLOR_F0_RED CEF_DOM_KEY_COLOR_F1_GREEN CEF_DOM_KEY_COLOR_F2_YELLOW
    CEF_DOM_KEY_COLOR_F3_BLUE CEF_DOM_KEY_COLOR_F4_GREY CEF_DOM_KEY_COLOR_F5_BROWN
    CEF_DOM_KEY_CLOSED_CAPTION_TOGGLE CEF_DOM_KEY_DIMMER CEF_DOM_KEY_DISPLAY_SWAP
    CEF_DOM_KEY_DVR CEF_DOM_KEY_EXIT CEF_DOM_KEY_FAVORITE_CLEAR0 CEF_DOM_KEY_FAVORITE_CLEAR1
    CEF_DOM_KEY_FAVORITE_CLEAR2 CEF_DOM_KEY_FAVORITE_CLEAR3 CEF_DOM_KEY_FAVORITE_RECALL0
    CEF_DOM_KEY_FAVORITE_RECALL1 CEF_DOM_KEY_FAVORITE_RECALL2 CEF_DOM_KEY_FAVORITE_RECALL3
    CEF_DOM_KEY_FAVORITE_STORE0 CEF_DOM_KEY_FAVORITE_STORE1 CEF_DOM_KEY_FAVORITE_STORE2
    CEF_DOM_KEY_FAVORITE_STORE3 CEF_DOM_KEY_GUIDE CEF_DOM_KEY_GUIDE_NEXT_DAY
    CEF_DOM_KEY_GUIDE_PREVIOUS_DAY CEF_DOM_KEY_INFO CEF_DOM_KEY_INSTANT_REPLAY CEF_DOM_KEY_LINK
    CEF_DOM_KEY_LIST_PROGRAM CEF_DOM_KEY_LIVE_CONTENT CEF_DOM_KEY_LOCK CEF_DOM_KEY_MEDIA_APPS
    CEF_DOM_KEY_MEDIA_AUDIO_TRACK CEF_DOM_KEY_MEDIA_LAST CEF_DOM_KEY_MEDIA_SKIP_BACKWARD
    CEF_DOM_KEY_MEDIA_SKIP_FORWARD CEF_DOM_KEY_MEDIA_SKIP CEF_DOM_KEY_MEDIA_STEP_BACKWARD
    CEF_DOM_KEY_MEDIA_STEP_FORWARD CEF_DOM_KEY_MEDIA_TOP_MENU CEF_DOM_KEY_NAVIGATE_IN
    CEF_DOM_KEY_NAVIGATE_NEXT CEF_DOM_KEY_NAVIGATE_OUT CEF_DOM_KEY_NAVIGATE_PREVIOUS
    CEF_DOM_KEY_NEXT_FAVORITE_CHANNEL CEF_DOM_KEY_NEXT_USER_PROFILE CEF_DOM_KEY_ON_DEMAND
    CEF_DOM_KEY_PAIRING CEF_DOM_KEY_PINP_DOWN CEF_DOM_KEY_PINP_MOVE CEF_DOM_KEY_PINP_TOGGLE
    CEF_DOM_KEY_PINP_UP CEF_DOM_KEY_PLAY_SPEED_DOWN CEF_DOM_KEY_PLAY_SPEED_RESET
    CEF_DOM_KEY_PLAY_SPEED_UP CEF_DOM_KEY_RANDOM_TOGGLE CEF_DOM_KEY_RC_LOW_BATTERY
    CEF_DOM_KEY_RECORD_SPEED_NEXT CEF_DOM_KEY_RF_BYPASS CEF_DOM_KEY_SCAN_CHANNELS_TOGGLE
    CEF_DOM_KEY_SCREEN_MODE_NEXT CEF_DOM_KEY_SETTINGS CEF_DOM_KEY_SPLIT_SCREEN_TOGGLE
    CEF_DOM_KEY_STB_INPUT CEF_DOM_KEY_STB_POWER CEF_DOM_KEY_SUBTITLE CEF_DOM_KEY_TELETEXT
    CEF_DOM_KEY_VIDEO_MODE_NEXT CEF_DOM_KEY_WINK CEF_DOM_KEY_ZOOM_TOGGLE
});

/// A DOM name in the form CEF's constants spell it, less the underscores:
/// `"ArrowLeft"` and `CEF_DOM_KEY_ARROW_LEFT` are both `ARROWLEFT`.
fn normalized(name: &str) -> String {
    name.chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|character| character.to_ascii_uppercase())
        .collect()
}

fn index(table: &[(&str, u32)], prefix: &str) -> HashMap<String, u32> {
    table
        .iter()
        .map(|(name, value)| (normalized(&name[prefix.len()..]), *value))
        .collect()
}

fn codes() -> &'static HashMap<String, u32> {
    static CODES_BY_NAME: OnceLock<HashMap<String, u32>> = OnceLock::new();
    CODES_BY_NAME.get_or_init(|| index(CODES, "CEF_DOM_CODE_"))
}

fn keys() -> &'static HashMap<String, u32> {
    static KEYS_BY_NAME: OnceLock<HashMap<String, u32>> = OnceLock::new();
    KEYS_BY_NAME.get_or_init(|| index(KEYS, "CEF_DOM_KEY_"))
}

/// Chromium's DomCode for a DOM `code`, or zero for one it doesn't know.
pub fn dom_code(code: &str) -> u32 {
    let name = match code {
        // Chromium names the letter keys for their US layout.
        letter if letter.len() == 4 && letter.starts_with("Key") => format!("US{}", &letter[3..]),
        "Delete" => "DEL".into(),
        // Toolkits call it Super; the DOM, and Chromium, Meta.
        "SuperLeft" | "OSLeft" => "METALEFT".into(),
        "SuperRight" | "OSRight" => "METARIGHT".into(),
        "AudioVolumeMute" => "VOLUMEMUTE".into(),
        "AudioVolumeDown" => "VOLUMEDOWN".into(),
        "AudioVolumeUp" => "VOLUMEUP".into(),
        code => normalized(code),
    };
    codes().get(&name).copied().unwrap_or(0)
}

/// What a key means.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Meaning {
    /// A key that types nothing by itself, by Chromium's DomKey.
    Named(u32),
    /// A key that types this.
    Text(String),
}

fn meaning(key: &str) -> Meaning {
    match key {
        "Space" => return Meaning::Text(" ".into()),
        "Delete" => return Meaning::Named(cef_dom_key_t::CEF_DOM_KEY_DEL as u32),
        "Super" => return Meaning::Named(cef_dom_key_t::CEF_DOM_KEY_META as u32),
        _ => {}
    }
    let mut characters = key.chars();
    if let (Some(_), None) = (characters.next(), characters.next()) {
        return Meaning::Text(key.into());
    }
    if let Some(value) = keys().get(&normalized(key)) {
        return Meaning::Named(*value);
    }
    if key.is_empty()
        || key
            .chars()
            .all(|character| character.is_ascii_alphanumeric())
    {
        // A name Chromium doesn't know, such as `"Unidentified"`.
        Meaning::Named(cef_dom_key_t::CEF_DOM_KEY_UNIDENTIFIED as u32)
    } else {
        Meaning::Text(key.into())
    }
}

/// Chromium's DomKey for a meaning: a named key's value, or the character
/// one types, flagged as Unicode.
fn dom_key(meaning: &Meaning) -> u32 {
    match meaning {
        Meaning::Named(value) => *value,
        Meaning::Text(text) => text.chars().next().map_or(
            cef_dom_key_t::CEF_DOM_KEY_UNIDENTIFIED as u32,
            |character| cef_dom_key_t::CEF_DOM_KEY_UNICODE_FLAG as u32 | u32::from(character),
        ),
    }
}

/// The Windows virtual-key code of a named key, by its normalized name.
fn named_key_code(name: &str, location: KeyLocation) -> i32 {
    match name {
        "BACKSPACE" => 0x08,
        "TAB" => 0x09,
        "CLEAR" => 0x0C,
        "ENTER" => 0x0D,
        "SHIFT" => 0x10,
        "CONTROL" => 0x11,
        "ALT" => 0x12,
        "PAUSE" => 0x13,
        "CAPSLOCK" => 0x14,
        "KANAMODE" | "HANGULMODE" => 0x15,
        "JUNJAMODE" => 0x17,
        "FINALMODE" => 0x18,
        "HANJAMODE" | "KANJIMODE" => 0x19,
        "ESCAPE" => 0x1B,
        "CONVERT" => 0x1C,
        "NONCONVERT" => 0x1D,
        "ACCEPT" => 0x1E,
        "MODECHANGE" => 0x1F,
        "PAGEUP" => 0x21,
        "PAGEDOWN" => 0x22,
        "END" => 0x23,
        "HOME" => 0x24,
        "ARROWLEFT" => 0x25,
        "ARROWUP" => 0x26,
        "ARROWRIGHT" => 0x27,
        "ARROWDOWN" => 0x28,
        "SELECT" => 0x29,
        "PRINT" => 0x2A,
        "EXECUTE" => 0x2B,
        "PRINTSCREEN" => 0x2C,
        "INSERT" => 0x2D,
        "DEL" | "DELETE" => 0x2E,
        "HELP" => 0x2F,
        "META" | "SUPER" if location == KeyLocation::Right => 0x5C,
        "META" | "SUPER" => 0x5B,
        "CONTEXTMENU" => 0x5D,
        "STANDBY" => 0x5F,
        "NUMLOCK" => 0x90,
        "SCROLLLOCK" => 0x91,
        "BROWSERBACK" => 0xA6,
        "BROWSERFORWARD" => 0xA7,
        "BROWSERREFRESH" => 0xA8,
        "BROWSERSTOP" => 0xA9,
        "BROWSERSEARCH" => 0xAA,
        "BROWSERFAVORITES" => 0xAB,
        "BROWSERHOME" => 0xAC,
        "AUDIOVOLUMEMUTE" => 0xAD,
        "AUDIOVOLUMEDOWN" => 0xAE,
        "AUDIOVOLUMEUP" => 0xAF,
        "MEDIATRACKNEXT" => 0xB0,
        "MEDIATRACKPREVIOUS" => 0xB1,
        "MEDIASTOP" => 0xB2,
        "MEDIAPLAYPAUSE" => 0xB3,
        "LAUNCHMAIL" => 0xB4,
        "LAUNCHMEDIAPLAYER" => 0xB5,
        "ALTGRAPH" => 0xE1,
        "PROCESS" => 0xE5,
        "ATTN" => 0xF6,
        "CRSEL" => 0xF7,
        "EXSEL" => 0xF8,
        "ERASEEOF" => 0xF9,
        "PLAY" => 0xFA,
        function if function.len() <= 3 && function.starts_with('F') => function[1..]
            .parse::<i32>()
            .ok()
            .filter(|number| (1..=24).contains(number))
            .map_or(0, |number| 0x6F + number),
        _ => 0,
    }
}

/// The Windows virtual-key code of the US layout's printable key, by
/// character.
fn us_character_key_code(character: char) -> i32 {
    match character {
        'a'..='z' => character.to_ascii_uppercase() as i32,
        'A'..='Z' | '0'..='9' => character as i32,
        ' ' => 0x20,
        ')' => 0x30,
        '!' => 0x31,
        '@' => 0x32,
        '#' => 0x33,
        '$' => 0x34,
        '%' => 0x35,
        '^' => 0x36,
        '&' => 0x37,
        '*' => 0x38,
        '(' => 0x39,
        ';' | ':' => 0xBA,
        '=' | '+' => 0xBB,
        ',' | '<' => 0xBC,
        '-' | '_' => 0xBD,
        '.' | '>' => 0xBE,
        '/' | '?' => 0xBF,
        '`' | '~' => 0xC0,
        '[' | '{' => 0xDB,
        '\\' | '|' => 0xDC,
        ']' | '}' => 0xDD,
        '\'' | '"' => 0xDE,
        _ => 0,
    }
}

/// The Windows virtual-key code of a printable key by where it is, as on a
/// US layout: what Chromium falls back to for a character the US layout
/// doesn't type, such as a Cyrillic letter, so shortcuts still work.
fn us_position_key_code(code: &str) -> i32 {
    match code {
        letter if letter.len() == 4 && letter.starts_with("Key") => {
            letter.as_bytes()[3].to_ascii_uppercase().into()
        }
        digit if digit.len() == 6 && digit.starts_with("Digit") => digit.as_bytes()[5].into(),
        numpad if numpad.len() == 7 && numpad.starts_with("Numpad") => {
            numpad[6..].parse::<i32>().map_or(0, |number| 0x60 + number)
        }
        "Space" => 0x20,
        "NumpadMultiply" => 0x6A,
        "NumpadAdd" => 0x6B,
        "NumpadComma" => 0x6C,
        "NumpadSubtract" => 0x6D,
        "NumpadDecimal" => 0x6E,
        "NumpadDivide" => 0x6F,
        "Semicolon" => 0xBA,
        "Equal" => 0xBB,
        "Comma" => 0xBC,
        "Minus" => 0xBD,
        "Period" => 0xBE,
        "Slash" => 0xBF,
        "Backquote" => 0xC0,
        "BracketLeft" => 0xDB,
        "Backslash" => 0xDC,
        "BracketRight" => 0xDD,
        "Quote" => 0xDE,
        "IntlBackslash" => 0xE2,
        "IntlRo" => 0xC1,
        _ => 0,
    }
}

fn windows_key_code(meaning: &Meaning, key: &str, code: &str, location: KeyLocation) -> i32 {
    match meaning {
        Meaning::Named(_) => named_key_code(&normalized(key), location),
        // Numeric keypad keys keep their own codes, as Chromium gives them.
        Meaning::Text(_) if location == KeyLocation::Numpad && us_position_key_code(code) != 0 => {
            us_position_key_code(code)
        }
        Meaning::Text(text) => match text.chars().next().map_or(0, us_character_key_code) {
            0 => us_position_key_code(code),
            key_code => key_code,
        },
    }
}

fn flag(set: bool, flag: cef_event_flags_t) -> u32 {
    if set { flag.0 } else { 0 }
}

/// CEF's event flags for held keyboard modifiers and mouse buttons.
pub fn flags(modifiers: Modifiers, buttons: &[MouseButton]) -> u32 {
    let mut flags = flag(modifiers.shift, cef_event_flags_t::CEF_EVENTFLAG_SHIFT_DOWN)
        | flag(
            modifiers.control,
            cef_event_flags_t::CEF_EVENTFLAG_CONTROL_DOWN,
        )
        | flag(modifiers.alt, cef_event_flags_t::CEF_EVENTFLAG_ALT_DOWN)
        | flag(
            modifiers.meta,
            cef_event_flags_t::CEF_EVENTFLAG_COMMAND_DOWN,
        )
        | flag(
            modifiers.caps_lock,
            cef_event_flags_t::CEF_EVENTFLAG_CAPS_LOCK_ON,
        )
        | flag(
            modifiers.num_lock,
            cef_event_flags_t::CEF_EVENTFLAG_NUM_LOCK_ON,
        );
    for button in buttons {
        flags |= match button {
            MouseButton::Left => cef_event_flags_t::CEF_EVENTFLAG_LEFT_MOUSE_BUTTON,
            MouseButton::Middle => cef_event_flags_t::CEF_EVENTFLAG_MIDDLE_MOUSE_BUTTON,
            MouseButton::Right => cef_event_flags_t::CEF_EVENTFLAG_RIGHT_MOUSE_BUTTON,
            MouseButton::Back => cef_event_flags_t::CEF_EVENTFLAG_BACK_MOUSE_BUTTON,
            MouseButton::Forward => cef_event_flags_t::CEF_EVENTFLAG_FORWARD_MOUSE_BUTTON,
        }
        .0;
    }
    flags
}

/// The modifiers held once a key event is done: a modifier key's own press
/// or release isn't in the modifiers the toolkit reports with it yet.
pub fn held_after(key: &str, pressed: bool, mut modifiers: Modifiers) -> Modifiers {
    match key {
        "Shift" => modifiers.shift = pressed,
        "Control" => modifiers.control = pressed,
        "Alt" => modifiers.alt = pressed,
        "Meta" | "Super" => modifiers.meta = pressed,
        _ => {}
    }
    modifiers
}

/// One keyboard event for CEF, in the form its `cef_keyboard_input_event_t`
/// takes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyboardEvent {
    pub kind: KeyKind,
    pub modifiers: u32,
    pub dom_code: u32,
    pub dom_key: u32,
    pub windows_key_code: i32,
    /// UTF-16, zero-terminated within its four units.
    pub text: [u16; 4],
    pub unmodified_text: [u16; 4],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyKind {
    RawKeyDown,
    KeyUp,
    Char,
}

/// What a key event becomes in CEF.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Translated {
    pub events: Vec<KeyboardEvent>,
    /// Text the key types that is too long for a character event, for the
    /// host to commit as an input method would.
    pub commit: Option<String>,
}

/// Up to three UTF-16 units of `text`, zero-terminated, or nothing when it
/// takes more.
fn short_utf16(text: &str) -> Option<[u16; 4]> {
    let mut units = [0; 4];
    for (index, unit) in text.encode_utf16().enumerate() {
        *units.get_mut(index).filter(|_| index < 3)? = unit;
    }
    Some(units)
}

/// A key's press or release as CEF's events: a raw key down, then a
/// character event for what it types; or a key up.
pub fn translate(
    pressed: bool,
    key: &str,
    code: &str,
    location: KeyLocation,
    modifiers: Modifiers,
    repeat: bool,
    composing: bool,
) -> Translated {
    let meaning = meaning(key);
    let mut flags = flags(modifiers, &[])
        | match location {
            KeyLocation::Standard => 0,
            KeyLocation::Left => cef_event_flags_t::CEF_EVENTFLAG_IS_LEFT.0,
            KeyLocation::Right => cef_event_flags_t::CEF_EVENTFLAG_IS_RIGHT.0,
            KeyLocation::Numpad => cef_event_flags_t::CEF_EVENTFLAG_IS_KEY_PAD.0,
        };
    if repeat {
        flags |= cef_event_flags_t::CEF_EVENTFLAG_IS_REPEAT.0;
    }
    // Enter types a carriage return, as Chromium's own keyboard events do.
    let typed = match (&meaning, key) {
        (Meaning::Text(text), _) => Some(text.clone()),
        (Meaning::Named(_), "Enter") => Some("\r".to_owned()),
        _ => None,
    };
    let units = typed.as_deref().and_then(short_utf16).unwrap_or_default();
    // A key reaching the page while an input method composes is one it
    // processed, as Chromium's own input method support reports it, so the
    // page doesn't also act on it.
    let (dom_key, windows_key_code) = if composing {
        (cef_dom_key_t::CEF_DOM_KEY_PROCESS as u32, 0xE5)
    } else {
        (
            dom_key(&meaning),
            windows_key_code(&meaning, key, code, location),
        )
    };
    let event = KeyboardEvent {
        kind: if pressed {
            KeyKind::RawKeyDown
        } else {
            KeyKind::KeyUp
        },
        modifiers: flags,
        dom_code: dom_code(code),
        dom_key,
        windows_key_code,
        text: units,
        unmodified_text: units,
    };
    let mut translated = Translated {
        events: vec![event.clone()],
        commit: None,
    };
    // A shortcut, or a key an input method is composing with, types nothing.
    // AltGr isn't Alt here: the characters it types arrive as the key.
    let types = pressed && !composing && !modifiers.control && !modifiers.alt && !modifiers.meta;
    if let Some(text) = typed.filter(|_| types) {
        match short_utf16(&text) {
            Some(units) => translated.events.push(KeyboardEvent {
                kind: KeyKind::Char,
                text: units,
                unmodified_text: units,
                ..event
            }),
            None => translated.commit = Some(text),
        }
    }
    translated
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(key: &str, code: &str, modifiers: Modifiers) -> Translated {
        translate(
            true,
            key,
            code,
            KeyLocation::Standard,
            modifiers,
            false,
            false,
        )
    }

    fn units(text: &str) -> [u16; 4] {
        short_utf16(text).unwrap()
    }

    #[test]
    fn every_normalized_name_is_unique() {
        assert_eq!(codes().len(), CODES.len());
        assert_eq!(keys().len(), KEYS.len());
    }

    #[test]
    fn a_letter_goes_down_and_types_itself() {
        let translated = press("a", "KeyA", Modifiers::default());
        let [down, typed] = &translated.events[..] else {
            panic!("{translated:?}")
        };
        assert_eq!(down.kind, KeyKind::RawKeyDown);
        assert_eq!(down.windows_key_code, 0x41);
        assert_eq!(down.dom_code, cef_dom_code_t::CEF_DOM_CODE_US_A as u32);
        assert_eq!(down.dom_key, 0x40_0000 | u32::from('a'));
        assert_eq!(typed.kind, KeyKind::Char);
        assert_eq!(typed.text, units("a"));
    }

    #[test]
    fn a_shortcut_types_nothing() {
        let control = Modifiers {
            control: true,
            ..Modifiers::default()
        };
        let translated = press("a", "KeyA", control);
        assert_eq!(translated.events.len(), 1);
        assert_eq!(
            translated.events[0].modifiers,
            cef_event_flags_t::CEF_EVENTFLAG_CONTROL_DOWN.0
        );
        assert_eq!(translated.events[0].windows_key_code, 0x41);
    }

    #[test]
    fn named_keys_take_chromium_s_names_and_codes() {
        let cases = [
            (
                "ArrowLeft",
                "ArrowLeft",
                cef_dom_key_t::CEF_DOM_KEY_ARROW_LEFT,
                0x25,
            ),
            (
                "Backspace",
                "Backspace",
                cef_dom_key_t::CEF_DOM_KEY_BACKSPACE,
                0x08,
            ),
            ("Delete", "Delete", cef_dom_key_t::CEF_DOM_KEY_DEL, 0x2E),
            ("Escape", "Escape", cef_dom_key_t::CEF_DOM_KEY_ESCAPE, 0x1B),
            ("Tab", "Tab", cef_dom_key_t::CEF_DOM_KEY_TAB, 0x09),
            ("F5", "F5", cef_dom_key_t::CEF_DOM_KEY_F5, 0x74),
            ("Super", "SuperLeft", cef_dom_key_t::CEF_DOM_KEY_META, 0x5B),
        ];
        for (key, code, dom_key, windows_key_code) in cases {
            let translated = press(key, code, Modifiers::default());
            assert_eq!(translated.events.len(), 1, "{key} types nothing");
            let event = &translated.events[0];
            assert_eq!(event.dom_key, dom_key as u32, "{key}");
            assert_ne!(event.dom_code, 0, "{code}");
            assert_eq!(event.windows_key_code, windows_key_code, "{key}");
        }
        assert_eq!(dom_code("Delete"), cef_dom_code_t::CEF_DOM_CODE_DEL as u32);
        assert_eq!(
            dom_code("SuperRight"),
            cef_dom_code_t::CEF_DOM_CODE_META_RIGHT as u32
        );
        assert_eq!(dom_code("NoSuchKey"), 0);
    }

    #[test]
    fn enter_and_space_type_and_a_release_types_nothing() {
        let enter = press("Enter", "Enter", Modifiers::default());
        assert_eq!(enter.events[1].text, units("\r"));
        let space = press("Space", "Space", Modifiers::default());
        assert_eq!(space.events[0].windows_key_code, 0x20);
        assert_eq!(space.events[1].text, units(" "));
        let release = translate(
            false,
            "a",
            "KeyA",
            KeyLocation::Standard,
            Modifiers::default(),
            false,
            false,
        );
        assert_eq!(release.events.len(), 1);
        assert_eq!(release.events[0].kind, KeyKind::KeyUp);
    }

    #[test]
    fn another_layout_s_letter_keeps_the_key_s_us_code() {
        let translated = press("ф", "KeyA", Modifiers::default());
        assert_eq!(translated.events[0].windows_key_code, 0x41);
        assert_eq!(translated.events[1].text, units("ф"));
        let shifted = press("?", "Slash", Modifiers::default());
        assert_eq!(shifted.events[0].windows_key_code, 0xBF);
    }

    #[test]
    fn keypad_digits_keep_their_own_codes() {
        let translated = translate(
            true,
            "7",
            "Numpad7",
            KeyLocation::Numpad,
            Modifiers::default(),
            false,
            false,
        );
        assert_eq!(translated.events[0].windows_key_code, 0x67);
        assert_ne!(
            translated.events[0].modifiers & cef_event_flags_t::CEF_EVENTFLAG_IS_KEY_PAD.0,
            0
        );
    }

    #[test]
    fn composing_types_nothing_and_long_text_is_committed() {
        let composing = translate(
            true,
            "a",
            "KeyA",
            KeyLocation::Standard,
            Modifiers::default(),
            false,
            true,
        );
        assert_eq!(composing.events.len(), 1);
        assert_eq!(composing.events[0].windows_key_code, 0xE5);
        assert_eq!(
            composing.events[0].dom_key,
            cef_dom_key_t::CEF_DOM_KEY_PROCESS as u32
        );
        assert_eq!(composing.events[0].dom_code, dom_code("KeyA"));
        let family = "\u{1F468}\u{200D}\u{1F469}";
        let long = press(family, "", Modifiers::default());
        assert_eq!(long.events.len(), 1);
        assert_eq!(long.commit.as_deref(), Some(family));
        let emoji = press("\u{1F600}", "", Modifiers::default());
        assert_eq!(emoji.events[1].text, units("\u{1F600}"));
    }

    #[test]
    fn a_modifier_key_holds_itself_once_pressed() {
        let held = held_after("Shift", true, Modifiers::default());
        assert!(held.shift);
        assert!(!held_after("Shift", false, held).shift);
        let flags = flags(held, &[MouseButton::Left, MouseButton::Right]);
        assert_eq!(
            flags,
            cef_event_flags_t::CEF_EVENTFLAG_SHIFT_DOWN.0
                | cef_event_flags_t::CEF_EVENTFLAG_LEFT_MOUSE_BUTTON.0
                | cef_event_flags_t::CEF_EVENTFLAG_RIGHT_MOUSE_BUTTON.0
        );
    }
}
