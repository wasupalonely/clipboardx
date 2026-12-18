//! Key bindings written by the user in `config.toml`, such as `Ctrl+U` or `Super+Shift+V`.
//!
//! This module only knows the text format and the rules; the terminal picker, the
//! window and the daemon's global hotkey each translate real key presses into a
//! `KeyBinding` and look it up here.

use std::fmt;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub(crate) struct Modifiers {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub super_key: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Key {
    /// A lowercase ASCII letter or a digit.
    Char(char),
    Enter,
    Escape,
    Tab,
    Space,
    Backspace,
    Delete,
    Insert,
    Home,
    End,
    PageUp,
    PageDown,
    Up,
    Down,
    Left,
    Right,
    /// F1 to F12.
    Function(u8),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct KeyBinding {
    pub modifiers: Modifiers,
    pub key: Key,
}

impl KeyBinding {
    pub const fn new(modifiers: Modifiers, key: Key) -> Self {
        Self { modifiers, key }
    }

    #[cfg(test)]
    pub const fn plain(key: Key) -> Self {
        Self::new(
            Modifiers {
                ctrl: false,
                alt: false,
                shift: false,
                super_key: false,
            },
            key,
        )
    }

    #[cfg(test)]
    pub const fn ctrl(key: Key) -> Self {
        Self::new(
            Modifiers {
                ctrl: true,
                alt: false,
                shift: false,
                super_key: false,
            },
            key,
        )
    }

    #[cfg(test)]
    pub const fn alt(key: Key) -> Self {
        Self::new(
            Modifiers {
                ctrl: false,
                alt: true,
                shift: false,
                super_key: false,
            },
            key,
        )
    }
}

/// Parses `Modifier+...+Key`, case-insensitively: `Ctrl+U`, `alt+enter`, `Super+Shift+V`.
pub(crate) fn parse_binding(text: &str) -> Result<KeyBinding, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("empty key binding".into());
    }
    let parts: Vec<&str> = text.split('+').map(str::trim).collect();
    let (key_name, modifier_names) = parts.split_last().expect("split always yields one part");
    if key_name.is_empty() {
        return Err(format!("missing key after `{text}`"));
    }

    let mut modifiers = Modifiers::default();
    for name in modifier_names {
        let flag = match name.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => &mut modifiers.ctrl,
            "alt" => &mut modifiers.alt,
            "shift" => &mut modifiers.shift,
            "super" | "win" => &mut modifiers.super_key,
            _ => return Err(format!("unknown modifier `{name}` in `{text}`")),
        };
        if *flag {
            return Err(format!("`{name}` appears twice in `{text}`"));
        }
        *flag = true;
    }

    // A modifier alone ("Ctrl+Shift") is a binding with its key missing.
    if is_modifier_name(key_name) {
        return Err(format!("missing key after `{text}`"));
    }
    let key = parse_key(key_name).ok_or_else(|| format!("unknown key `{key_name}` in `{text}`"))?;
    Ok(KeyBinding::new(modifiers, key))
}

fn is_modifier_name(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "ctrl" | "control" | "alt" | "shift" | "super" | "win"
    )
}

fn parse_key(name: &str) -> Option<Key> {
    let lower = name.to_ascii_lowercase();
    let mut characters = lower.chars();
    if let (Some(only), None) = (characters.next(), characters.next()) {
        return (only.is_ascii_lowercase() || only.is_ascii_digit()).then_some(Key::Char(only));
    }
    let key = match lower.as_str() {
        "enter" | "return" => Key::Enter,
        "esc" | "escape" => Key::Escape,
        "tab" => Key::Tab,
        "space" => Key::Space,
        "backspace" => Key::Backspace,
        "delete" | "del" => Key::Delete,
        "insert" | "ins" => Key::Insert,
        "home" => Key::Home,
        "end" => Key::End,
        "pageup" => Key::PageUp,
        "pagedown" => Key::PageDown,
        "up" => Key::Up,
        "down" => Key::Down,
        "left" => Key::Left,
        "right" => Key::Right,
        function => {
            let number: u8 = function.strip_prefix('f')?.parse().ok()?;
            return (1..=12).contains(&number).then_some(Key::Function(number));
        }
    };
    Some(key)
}

/// Rules for keys handled inside the picker, where typing goes to the search:
/// letters, digits and Space need Ctrl, and Super never reaches the picker because
/// the desktop keeps it.
pub(crate) fn check_picker_binding(binding: &KeyBinding) -> Result<(), String> {
    if binding.modifiers.super_key {
        return Err(format!(
            "`{binding}` never reaches the picker: the desktop keeps Super"
        ));
    }
    let types_text = matches!(binding.key, Key::Char(_) | Key::Space);
    if types_text && !binding.modifiers.ctrl {
        return Err(format!(
            "`{binding}` would type into the search; letters, digits and Space need Ctrl"
        ));
    }
    Ok(())
}

/// Rules for the global hotkey the daemon takes from every program: it needs Ctrl,
/// Alt or Super (a function key may go alone), or it would steal plain typing.
pub(crate) fn check_global_binding(binding: &KeyBinding) -> Result<(), String> {
    let modifiers = binding.modifiers;
    let strong_modifier = modifiers.ctrl || modifiers.alt || modifiers.super_key;
    if strong_modifier || matches!(binding.key, Key::Function(_)) {
        return Ok(());
    }
    Err(format!(
        "`{binding}` would be taken from every program; add Ctrl, Alt or Super"
    ))
}

impl fmt::Display for KeyBinding {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let modifiers = [
            (self.modifiers.super_key, "Super"),
            (self.modifiers.ctrl, "Ctrl"),
            (self.modifiers.alt, "Alt"),
            (self.modifiers.shift, "Shift"),
        ];
        for (_, name) in modifiers.iter().filter(|(held, _)| *held) {
            write!(formatter, "{name}+")?;
        }
        match self.key {
            Key::Char(character) => write!(formatter, "{}", character.to_ascii_uppercase()),
            Key::Function(number) => write!(formatter, "F{number}"),
            Key::Escape => write!(formatter, "Esc"),
            named => write!(formatter, "{named:?}"),
        }
    }
}

/// What a key does inside the picker. Typing and Backspace are not commands: they
/// always edit the search.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PickerCommand {
    Paste,
    CopyOnly,
    Up,
    Down,
    ClearSearch,
    Close,
    Pin,
    Actions,
}

impl PickerCommand {
    pub const ALL: [PickerCommand; 8] = [
        PickerCommand::Paste,
        PickerCommand::CopyOnly,
        PickerCommand::Up,
        PickerCommand::Down,
        PickerCommand::ClearSearch,
        PickerCommand::Close,
        PickerCommand::Pin,
        PickerCommand::Actions,
    ];

    /// Its setting in `config.toml`.
    pub fn setting(self) -> &'static str {
        match self {
            PickerCommand::Paste => "keys.paste",
            PickerCommand::CopyOnly => "keys.copy_only",
            PickerCommand::Up => "keys.up",
            PickerCommand::Down => "keys.down",
            PickerCommand::ClearSearch => "keys.clear_search",
            PickerCommand::Close => "keys.close",
            PickerCommand::Pin => "keys.pin",
            PickerCommand::Actions => "keys.actions",
        }
    }

    /// Commands added after the first `[keys]` release: their default keys may already
    /// be bound to something else in an existing config.
    fn default_yields(self) -> bool {
        matches!(self, PickerCommand::Pin | PickerCommand::Actions)
    }

    fn default_bindings(self) -> &'static [&'static str] {
        match self {
            PickerCommand::Paste => &["Enter"],
            PickerCommand::CopyOnly => &["Alt+Enter"],
            PickerCommand::Up => &["Up", "Ctrl+P"],
            PickerCommand::Down => &["Down", "Ctrl+N"],
            PickerCommand::ClearSearch => &["Ctrl+U"],
            PickerCommand::Close => &["Esc", "Ctrl+C"],
            PickerCommand::Pin => &["Ctrl+T"],
            PickerCommand::Actions => &["Tab"],
        }
    }
}

/// A setting that cannot be used, with the reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InvalidSetting {
    pub setting: String,
    pub message: String,
}

/// The picker's key map: each binding triggers exactly one command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PickerKeys {
    bindings: Vec<(KeyBinding, PickerCommand)>,
}

impl Default for PickerKeys {
    fn default() -> Self {
        let defaults = PickerCommand::ALL.map(|command| {
            let texts = command
                .default_bindings()
                .iter()
                .map(|text| (*text).to_owned());
            (command, texts.collect())
        });
        Self::from_texts(&defaults).expect("default picker keys are valid")
    }
}

impl PickerKeys {
    /// Builds the key map from the user's text for each command; commands missing
    /// from `texts` keep their defaults. Fails on a binding that does not parse, one
    /// the picker cannot receive, or one bound to two commands.
    /// Every binding must be unique. The one exception: a default key of a command
    /// added after configs were already written (see `default_yields`) is left out
    /// when a configured key uses it, so those configs keep loading.
    pub fn from_texts(texts: &[(PickerCommand, Vec<String>)]) -> Result<Self, InvalidSetting> {
        let configured_bindings: Vec<KeyBinding> = texts
            .iter()
            .flat_map(|(_, texts)| texts)
            .filter_map(|text| parse_binding(text).ok())
            .collect();
        let mut bindings: Vec<(KeyBinding, PickerCommand)> = Vec::new();
        for command in PickerCommand::ALL {
            let configured = texts.iter().find(|(named, _)| *named == command);
            let command_texts: Vec<String> = match configured {
                Some((_, texts)) => texts.clone(),
                None => command
                    .default_bindings()
                    .iter()
                    .map(|text| (*text).to_owned())
                    .collect(),
            };
            for text in &command_texts {
                let invalid = |message: String| InvalidSetting {
                    setting: command.setting().to_owned(),
                    message,
                };
                let binding = parse_binding(text).map_err(invalid)?;
                if configured.is_none()
                    && command.default_yields()
                    && configured_bindings.contains(&binding)
                {
                    continue;
                }
                check_picker_binding(&binding).map_err(invalid)?;
                if let Some((_, other)) = bindings.iter().find(|(bound, _)| *bound == binding) {
                    return Err(invalid(format!(
                        "`{binding}` is already bound to {}",
                        other.setting()
                    )));
                }
                bindings.push((binding, command));
            }
        }
        Ok(Self { bindings })
    }

    pub fn command_for(&self, binding: &KeyBinding) -> Option<PickerCommand> {
        self.bindings
            .iter()
            .find(|(bound, _)| bound == binding)
            .map(|(_, command)| *command)
    }

    /// The command for a key as it was pressed. A binding with exactly these modifiers
    /// wins; otherwise extra modifiers are let go, Shift first, so `Shift+Enter` still
    /// pastes and `Ctrl+Alt+Enter` still copies with the default keys. Letters and
    /// digits never fall back to a plain binding: those cannot be bound.
    pub fn command_for_pressed(&self, pressed: &KeyBinding) -> Option<PickerCommand> {
        // (drop Shift, drop Ctrl, drop Alt), from the most specific match to the least.
        const RELAXATIONS: [(bool, bool, bool); 5] = [
            (false, false, false),
            (true, false, false),
            (true, true, false),
            (true, false, true),
            (true, true, true),
        ];
        RELAXATIONS
            .iter()
            .find_map(|&(drop_shift, drop_ctrl, drop_alt)| {
                let modifiers = Modifiers {
                    shift: pressed.modifiers.shift && !drop_shift,
                    ctrl: pressed.modifiers.ctrl && !drop_ctrl,
                    alt: pressed.modifiers.alt && !drop_alt,
                    super_key: pressed.modifiers.super_key,
                };
                self.command_for(&KeyBinding::new(modifiers, pressed.key))
            })
    }

    /// The first binding of `command`, for help lines; `None` when it has none.
    pub fn first_binding(&self, command: PickerCommand) -> Option<KeyBinding> {
        self.bindings
            .iter()
            .find(|(_, bound_command)| *bound_command == command)
            .map(|(binding, _)| *binding)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with(ctrl: bool, alt: bool, shift: bool, super_key: bool, key: Key) -> KeyBinding {
        KeyBinding::new(
            Modifiers {
                ctrl,
                alt,
                shift,
                super_key,
            },
            key,
        )
    }

    #[test]
    fn single_keys_parse_by_name_case_insensitively() {
        assert_eq!(parse_binding("Enter"), Ok(KeyBinding::plain(Key::Enter)));
        assert_eq!(parse_binding("return"), Ok(KeyBinding::plain(Key::Enter)));
        assert_eq!(parse_binding("ESC"), Ok(KeyBinding::plain(Key::Escape)));
        assert_eq!(parse_binding("Escape"), Ok(KeyBinding::plain(Key::Escape)));
        assert_eq!(parse_binding("pageup"), Ok(KeyBinding::plain(Key::PageUp)));
        assert_eq!(
            parse_binding("F12"),
            Ok(KeyBinding::plain(Key::Function(12)))
        );
        assert_eq!(parse_binding("Up"), Ok(KeyBinding::plain(Key::Up)));
        assert_eq!(parse_binding("del"), Ok(KeyBinding::plain(Key::Delete)));
    }

    #[test]
    fn letters_and_digits_are_stored_lowercase() {
        assert_eq!(
            parse_binding("Ctrl+U"),
            Ok(KeyBinding::ctrl(Key::Char('u')))
        );
        assert_eq!(
            parse_binding("ctrl+7"),
            Ok(KeyBinding::ctrl(Key::Char('7')))
        );
    }

    #[test]
    fn modifiers_combine_in_any_order_and_spacing() {
        assert_eq!(
            parse_binding("Super+Shift+V"),
            Ok(with(false, false, true, true, Key::Char('v')))
        );
        assert_eq!(
            parse_binding(" shift + super + v "),
            Ok(with(false, false, true, true, Key::Char('v')))
        );
        assert_eq!(
            parse_binding("Control+Alt+Delete"),
            Ok(with(true, true, false, false, Key::Delete))
        );
        assert_eq!(
            parse_binding("Win+Space"),
            Ok(with(false, false, false, true, Key::Space))
        );
    }

    #[test]
    fn invalid_bindings_explain_the_problem() {
        let error_of = |text: &str| parse_binding(text).unwrap_err();

        assert_eq!(error_of(""), "empty key binding");
        assert_eq!(error_of("Ctrl+"), "missing key after `Ctrl+`");
        assert_eq!(error_of("Ctrl+Shift"), "missing key after `Ctrl+Shift`");
        assert_eq!(
            error_of("Ctrl+Ctrl+U"),
            "`Ctrl` appears twice in `Ctrl+Ctrl+U`"
        );
        assert_eq!(error_of("Hyper+U"), "unknown modifier `Hyper` in `Hyper+U`");
        assert_eq!(error_of("Ctrl+Ñ"), "unknown key `Ñ` in `Ctrl+Ñ`");
        assert_eq!(error_of("F13"), "unknown key `F13` in `F13`");
        assert_eq!(error_of("Ctrl+U+P"), "unknown modifier `U` in `Ctrl+U+P`");
    }

    #[test]
    fn bindings_print_in_a_canonical_form() {
        assert_eq!(
            parse_binding("shift+super+v").unwrap().to_string(),
            "Super+Shift+V"
        );
        assert_eq!(
            parse_binding("alt+ctrl+pagedown").unwrap().to_string(),
            "Ctrl+Alt+PageDown"
        );
        assert_eq!(parse_binding("f5").unwrap().to_string(), "F5");
        assert_eq!(parse_binding("escape").unwrap().to_string(), "Esc");
    }

    #[test]
    fn picker_accepts_special_keys_with_any_modifier_and_letters_with_ctrl() {
        for text in [
            "Enter",
            "Alt+Enter",
            "Shift+Tab",
            "Ctrl+U",
            "Ctrl+Shift+K",
            "F2",
        ] {
            let binding = parse_binding(text).unwrap();
            assert_eq!(check_picker_binding(&binding), Ok(()), "{text}");
        }
    }

    #[test]
    fn picker_rejects_keys_that_would_type_into_the_search_or_never_arrive() {
        let reason = |text: &str| check_picker_binding(&parse_binding(text).unwrap()).unwrap_err();

        assert_eq!(
            reason("J"),
            "`J` would type into the search; letters, digits and Space need Ctrl"
        );
        assert_eq!(
            reason("Alt+J"),
            "`Alt+J` would type into the search; letters, digits and Space need Ctrl"
        );
        assert_eq!(
            reason("Space"),
            "`Space` would type into the search; letters, digits and Space need Ctrl"
        );
        assert_eq!(
            reason("Super+Enter"),
            "`Super+Enter` never reaches the picker: the desktop keeps Super"
        );
    }

    fn texts(command: PickerCommand, bindings: &[&str]) -> (PickerCommand, Vec<String>) {
        (
            command,
            bindings.iter().map(|text| (*text).to_owned()).collect(),
        )
    }

    #[test]
    fn default_picker_keys_are_the_historical_ones() {
        let keys = PickerKeys::default();
        let command = |text: &str| keys.command_for(&parse_binding(text).unwrap());

        assert_eq!(command("Enter"), Some(PickerCommand::Paste));
        assert_eq!(command("Alt+Enter"), Some(PickerCommand::CopyOnly));
        assert_eq!(command("Up"), Some(PickerCommand::Up));
        assert_eq!(command("Ctrl+P"), Some(PickerCommand::Up));
        assert_eq!(command("Down"), Some(PickerCommand::Down));
        assert_eq!(command("Ctrl+N"), Some(PickerCommand::Down));
        assert_eq!(command("Ctrl+U"), Some(PickerCommand::ClearSearch));
        assert_eq!(command("Esc"), Some(PickerCommand::Close));
        assert_eq!(command("Ctrl+C"), Some(PickerCommand::Close));
        assert_eq!(command("Ctrl+T"), Some(PickerCommand::Pin));
        assert_eq!(command("Tab"), Some(PickerCommand::Actions));
    }

    #[test]
    fn configured_commands_replace_their_defaults_and_others_keep_theirs() {
        let keys = PickerKeys::from_texts(&[
            texts(PickerCommand::Paste, &["Tab", "Ctrl+Enter"]),
            texts(PickerCommand::Close, &["Ctrl+Q"]),
        ])
        .unwrap();
        let command = |text: &str| keys.command_for(&parse_binding(text).unwrap());

        assert_eq!(command("Tab"), Some(PickerCommand::Paste));
        assert_eq!(command("Ctrl+Enter"), Some(PickerCommand::Paste));
        assert_eq!(command("Enter"), None);
        assert_eq!(command("Ctrl+Q"), Some(PickerCommand::Close));
        assert_eq!(command("Esc"), None);
        assert_eq!(command("Ctrl+U"), Some(PickerCommand::ClearSearch));
        assert_eq!(
            keys.first_binding(PickerCommand::Paste),
            Some(KeyBinding::plain(Key::Tab))
        );
    }

    #[test]
    fn a_command_can_be_left_without_keys() {
        let keys = PickerKeys::from_texts(&[texts(PickerCommand::CopyOnly, &[])]).unwrap();

        assert_eq!(keys.first_binding(PickerCommand::CopyOnly), None);
        assert_eq!(keys.command_for(&KeyBinding::alt(Key::Enter)), None);
    }

    #[test]
    fn a_binding_used_by_two_commands_names_both_settings() {
        let invalid =
            PickerKeys::from_texts(&[texts(PickerCommand::CopyOnly, &["Ctrl+U"])]).unwrap_err();

        assert_eq!(
            invalid,
            InvalidSetting {
                setting: "keys.clear_search".into(),
                message: "`Ctrl+U` is already bound to keys.copy_only".into(),
            }
        );
    }

    #[test]
    fn unparsable_or_unreachable_bindings_name_their_setting() {
        let unparsable =
            PickerKeys::from_texts(&[texts(PickerCommand::Up, &["Ctrl+Hyper"])]).unwrap_err();
        let typing = PickerKeys::from_texts(&[texts(PickerCommand::Down, &["J"])]).unwrap_err();

        assert_eq!(unparsable.setting, "keys.up");
        assert_eq!(unparsable.message, "unknown key `Hyper` in `Ctrl+Hyper`");
        assert_eq!(typing.setting, "keys.down");
        assert!(typing.message.contains("would type into the search"));
    }

    #[test]
    fn actions_default_to_tab() {
        assert_eq!(PickerCommand::Actions.setting(), "keys.actions");
        assert_eq!(
            PickerKeys::default()
                .first_binding(PickerCommand::Actions)
                .map(|binding| binding.to_string()),
            Some("Tab".to_owned())
        );
    }

    #[test]
    fn a_configured_key_takes_over_the_default_of_a_newer_command() {
        let keys = PickerKeys::from_texts(&[
            (PickerCommand::Paste, vec!["Tab".to_owned()]),
            (PickerCommand::Close, vec!["Ctrl+T".to_owned()]),
        ])
        .unwrap();

        assert_eq!(
            keys.command_for(&parse_binding("Tab").unwrap()),
            Some(PickerCommand::Paste)
        );
        assert_eq!(
            keys.command_for(&parse_binding("Ctrl+T").unwrap()),
            Some(PickerCommand::Close)
        );
        assert_eq!(keys.first_binding(PickerCommand::Actions), None);
        assert_eq!(keys.first_binding(PickerCommand::Pin), None);
    }

    #[test]
    fn two_configured_commands_still_cannot_share_a_key() {
        let clash = PickerKeys::from_texts(&[
            (PickerCommand::Paste, vec!["Tab".to_owned()]),
            (PickerCommand::Actions, vec!["Tab".to_owned()]),
        ])
        .unwrap_err();

        assert_eq!(clash.message, "`Tab` is already bound to keys.paste");
    }

    #[test]
    fn pin_defaults_to_ctrl_t() {
        assert_eq!(PickerCommand::Pin.setting(), "keys.pin");
        assert_eq!(
            PickerKeys::default()
                .first_binding(PickerCommand::Pin)
                .map(|binding| binding.to_string()),
            Some("Ctrl+T".to_owned())
        );
    }

    #[test]
    fn global_hotkeys_need_a_strong_modifier_unless_they_are_function_keys() {
        for text in ["Super+Shift+V", "Ctrl+Alt+H", "Alt+Space", "F9", "Shift+F9"] {
            let binding = parse_binding(text).unwrap();
            assert_eq!(check_global_binding(&binding), Ok(()), "{text}");
        }
    }

    #[test]
    fn global_hotkeys_that_would_steal_typing_are_rejected() {
        let reason = |text: &str| check_global_binding(&parse_binding(text).unwrap()).unwrap_err();

        assert_eq!(
            reason("Shift+V"),
            "`Shift+V` would be taken from every program; add Ctrl, Alt or Super"
        );
        assert_eq!(
            reason("Enter"),
            "`Enter` would be taken from every program; add Ctrl, Alt or Super"
        );
    }
}
