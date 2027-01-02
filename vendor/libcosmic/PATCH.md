# Targeted native accessibility button actions

Upstream: https://github.com/pop-os/libcosmic.git
Revision: caec74c2559924443f12fc6faf97a5bcefe6271d
Bundled cosmic-icons submodule: 5252095787cc96e2aed64604158f94e450703455

This copy contains only the libcosmic package, its embedded fonts, translations,
and scalable bundled icons: build.rs embeds them all on non-Unix/macOS targets,
and `src/widget/icon/bundle.rs` the ones the widgets draw on the others.
Sibling packages and the iced workspace are not vendored here. Their original
path dependencies point to the exact same pinned Git revision. Inherited registry
dependencies are expanded from the upstream workspace with their original version
and default-feature settings. Package features are unchanged apart from the
ashpd portal features under "Desktop portals through ashpd 0.13".

The button event helper now checks IdEq against its own widget ID before handling
or capturing native accessibility actions. Upstream ignored this ID and captured
all actions, preventing later siblings (including editable workspace fields) from
receiving them and letting an unrelated button react to Click. Native numeric IDs
must match the numeric component of a named widget ID, hence IdEq instead of
ordinary PartialEq.

The application regression mounts unrelated buttons before an editable field,
then dispatches numeric IDs from the emitted accessibility tree. It checks editing
reaches the field and a targeted click reaches only the intended button.

# Overlays inside buttons keep their screen translation

`Button::overlay` and the Wayland `Tooltip::overlay` added their own layout
position to the `translation` they pass to their content. iced layouts are
already absolute, so every overlay raised from inside a button, such as a
tooltip or popover on a control within a list row or card, was displaced by
the button's origin. Both now pass `translation` through unchanged, as iced's
own button does.

The application regressions raise a tooltip and a popover from a control in an
offset `button::custom` and check that each overlay is anchored to its control,
with any ancestor translation applied once.

# Text input cursors stop blinking

`TextInput` blinks with `iced_core::text::Blink` (see `vendor/iced-core`). Ten
seconds after its last input, the cursor rests visible and the input asks for
no more redraws. Upstream it repainted the window every 500 ms for as long as it
kept focus. Typing, a click, an input-method commit or returning to the window
restarts the blink; the last is new, since upstream's blink never stopped.
It reads the schedule through `Blink::current()`, so the desktop's blink
interval and timeout apply, and a desktop that turns blinking off holds the
cursor steady.

# Disabled buttons are not focus stops

`Button::operate` reported every button to focus operations as a stop, so Tab
and Shift+Tab landed on buttons without `on_press` or `on_press_down`, which
nothing can activate. A disabled button now reports its focus state through a
wrapper whose `Focusable::is_focus_stop` is false (see
`vendor/iced-core/README.cagents.md`), so traversal passes it over. It is still
reported, because the app locates buttons such as a selected tab through focus
operations. A button disabled while focused keeps its focus, and Tab moves on
from it. Where its style rings focus with an outline, or with a border only a
focused button has, it also keeps that
ring: the disabled style takes it from the focused active one, so the
keyboard isn't left where it can't be seen. A release clears the pressed state
of a button disabled since its press.

`Button::focus_stop` keeps a disabled button a stop, for one that is disabled
for a moment, such as Refresh while its check runs and shortly after, so a
popover still opens on it.

The application regression `disabled_buttons_are_not_focus_stops` in
`crates/cagents-ui-kit/src/ui_controls/button.rs` covers traversal in both
directions, locating, disabling a focused button and one kept a stop. Those in
`icon_button.rs` there cover a disabled button's focus and release.

`Button::tab_stop(false)` passes over a button that can be pressed, for one
that does what the control beside it does, such as a project's chevron beside
a heading that folds. `a_chevron_is_a_tab_stop_only_where_its_heading_does_not_fold`
in `crates/cagents-ui-kit/src/sidebar/tests.rs` covers it.

# A button can say it is the selected one

`Button::selected` only draws a button as selected. `Button::current` also
sets `selected` on its accessibility node. It is set apart because a toggle is
drawn the same way and says `toggled` instead, and an option in a list already
says it is selected. `current_rows_say_they_are_selected` in
`crates/cagents-ui-kit/src/sidebar/tests.rs` and
`the_current_tab_says_it_is_selected` in
`crates/cagents-ui-kit/src/ui_controls/tabs.rs` cover it.

# A button can act as it is pressed

A button acts when the mouse is let go over it, so that a press can be taken
back by moving away. For one that only shows something else, such as a row of a
list, that is a wait and little more: a click takes a hand about a tenth of a
second, and a touchpad that taps to click says that the button is up 180 ms
after the finger has lifted, since the tap could still become a drag.
`Button::acts_on_press` has the mouse do what `on_press` gives as it goes down.
A finger still acts as it lifts, as it may be about to scroll, and the keyboard
and assistive technology press the button as before.
`a_button_that_acts_on_press_acts_once_however_it_is_pressed` in
`crates/cagents-ui-kit/src/ui_controls/button.rs` covers it.

# The settings portal reconnects with a backoff

`desktop_settings` reconnected to the desktop settings portal as soon as both
of its change streams ended. When the session bus is gone, every call fails at
once, so the subscription spun and logged five errors per pass (about 6,000
passes while an application shut down after its session ended). It now waits
before reconnecting, one second after a working connection ends and doubling
after each consecutive failure up to a minute, as it already did when the
proxy could not be created. Reading a setting resets the wait. Without the
`tokio` feature there is no timer, so the subscription stops there instead, as
the proxy failure path already did.

# Menu shortcut hints read as the application's chords

`KeyBind`'s `Display`, which a menu prints beside each item, wrote every
modifier by its `Debug` name joined with ` + ` in the order they were listed,
so Command read as `Super` on macOS and arrows as `ArrowLeft`. It now writes
the text form of the key caps the application draws for the same chord:
`Ctrl+Shift+T` with modifiers in a fixed order, arrows as `←`, and on macOS
the menu symbols in Apple's order, `⇧⌘T`.

The application's `menu_hints_name_keys_as_their_key_caps_do` regression
compares each hint with the label of the chord it was built from.

# Popups name whether they take the keyboard without a grab

`SctkPopupSettings` has a `takes_keyboard` field in the vendored runtime (see
`vendor/iced-runtime/README.cagents.md`). Every popup libcosmic creates sets
it to false, so they behave as before: they grab, or they don't take keys.

# Dropdown rows use the menu's own component states

The dropdown menu paints its popup with the background container's component
fill, but took its hovered and selected row fills from the primary container,
whose states are made for a different fill: too strong on a light menu and
barely visible on a dark one. Both now come from the background container's
component fill, as the menu bar's and context menus' rows do. The row the
pointer or keyboard highlights is filled as a menu's row is (see "Menu rows
fill their current row with the menu's ink" below), whether or not it is the
current choice: chosen rows are marked by their check and accent text.

# Menu rows fill their current row with the menu's ink

A `MenuItem` or `MenuFolder` button, the rows of context menus, the menu bar's
menus and the popover menus cagents draws with them, took COSMIC's hover state
for the row the pointer or keyboard is on. In a light theme that sat a shade
from a plain row, so the row a click or Enter takes was hard to pick out.
Hovered or pressed, such a row is now the menu's surface tinted with its ink
(`MENU_ROW_TINT`), as cagents' own menus, pickers and command palette fill the
row Enter takes (`design::chosen_tint`), and a high-contrast theme rings it.
Every other button keeps COSMIC's states.

`ui_controls::popover::tests::cosmic_menus_fill_their_current_row_as_the_applications_do`
in `crates/cagents-ui-kit` keeps the two in step.

# Text inputs and buttons ignore repeats of keys pressed elsewhere

`TextInput` and `Button` capture and ignore a repeated key whose press they
did not see while focused (`keyboard::Held`, see
`vendor/iced-core/README.cagents.md`). A held Enter on a control that moves
focus would otherwise submit the field, or press the button, it lands on
(cagents #7283). A key held on the control itself still repeats there.

# Buttons centre their content vertically

`button::layout` gave its content the button's own minimum height and placed
it at the top of the button, after the padding. In a `button::custom` given a
fixed height, such as a row, tab, chip or separator, text and rows were
stretched to that height and drew what they hold from their top, so a label
sat high unless the caller filled the button and centred its content itself,
as libcosmic's own text and icon buttons do (cagents #7894). The content now
keeps its own height, as in iced's `Container`, and sits on the middle of the
space the padding leaves; content taller than that space starts at its top,
as before. Content that fills the button, and a button that shrinks to its
content, lay out as they did. The minimum width still reaches the content, so
horizontal placement is unchanged: a label centred across a fixed-width button
stays centred, and a row's label stays at its leading edge.

`ui_controls::button::tests::a_fixed_height_button_centres_its_content`
covers it.

# An open dropdown offers its state to operations

`Dropdown::operate` reported its state only through `Operation::focusable`,
so nothing outside the widget could close an open menu: the
`operation::Dropdown` trait had no way in, since upstream's `close` and
`open` operations are commented out. While its menu is open, and not already
closing, it now also offers its `State` through `Operation::custom`, where an
operation can downcast it and call `operation::Dropdown::close`. cagents
closes a dropdown left open beneath the command palette this way (cagents
#7972). A closed dropdown offers nothing, so an operation that closes every
open popup it meets counts only the open ones. `operation::Dropdown::close`
also retires the open menu's keyboard, as losing focus does, so a menu drawn
as its own surface stops answering keys at once.

`interaction::tests::a_front_taking_the_keyboard_closes_a_dropdown_beneath`
in `crates/cagents-ui-kit/src/interaction.rs` covers it.

# Window controls in the ink

A focused `Container::HeaderBar` gave the icons inside it, the window's
minimize, maximize and close controls among them, the accent text color, while
its text took the surface's ink. In a light theme that drew the window
controls blue beside the application's neutral toolbar icons. A focused header
now gives its icons the same ink as its text; an unfocused one still mutes
both, and the controls' own hover fill is unchanged.

# Widgets carry the icons they draw

On Linux a named icon came only from an installed icon theme, and one found
nowhere drew nothing: without the COSMIC icons the window's close button was an
empty circle under the pointer and invisible otherwise. The icons these widgets
name themselves are now embedded there too. They are COSMIC's own, so they are
drawn straight away under that theme, the default; under another, that theme's
come first. A name found in no theme also takes its embedded icon before its
shortened names are tried, which are other icons. One found nowhere at all, such
as an installed program's, draws COSMIC's icon for a program; `Named::found`
tells a caller that has a better one.

`the_widgets_icons_need_no_icon_theme` in
`crates/cagents-ui/src/app/chrome_ui/tests.rs` reads the names out of the
widgets' source, so a new one has to be embedded too.

# Buttons are named by the text they show

`Button::a11y_nodes` labelled its node only when the caller set `.name(..)`, so
assistive technology read a text-only button as "button" (#2203). A button with
neither a name nor a `labelled_by` now takes the text in its content, in reading
order, leaving out any control inside it. AccessKit's own name-from-contents
rule doesn't apply, because iced's text reports itself as a paragraph rather
than a label. The header bar's window controls, which show only icons, are named
Minimize, Maximize or Restore, and Close.

`a_button_without_a_name_is_named_by_its_text` in
`crates/cagents-ui-kit/src/ui_controls/button.rs` and
`the_window_controls_say_what_they_do` in
`crates/cagents-ui/src/app/chrome_ui/tests.rs` check both.

# Desktop portals through ashpd 0.13

The portals use ashpd 0.13, which takes randomness from `getrandom` 0.4 rather
than `rand` 0.9, so the UI builds one ashpd, shared with its widgets, and no
second `rand` generation. This backports the ashpd part of upstream commit
20641d68fe70353ec75a37799046b4b7982b206a ("chore: remove `async-std`
feature"): the `xdg-portal` feature now names the ashpd portals it uses
(`settings`, `file_chooser` and `documents`), since ashpd 0.13 gates each
portal behind its own feature, and the document portal's file transfer passes
its options structs. Naming `dep:ashpd` also retires the implicit `ashpd`
feature, which nothing here enables. ashpd 0.13 returns its own URI type for
chosen files, so the file chooser parses each into a `url::Url` when the
response arrives, and a single-file or folder dialog that returns no selection
reads as cancelled rather than panicking in `url()`. The `async-std` feature,
which upstream removes, maps to ashpd's renamed `async-io` runtime.

# The open dialog starts in the directory it is given

`open::Dialog::directory` reached only the `rfd` backend; the portal's request
now carries it as `current_folder`, which ashpd 0.13 exposes. Without it GTK's
chooser opens on "Recent", which is empty for someone new and never lists
folders.

# A dismissed file dialog is a cancel

The portal answers a file dialog with response code 1 when the person presses
Cancel and 2 when the interaction "ended some other way", which GTK's chooser
sends for Escape and for closing its window. ashpd reports both as
`ashpd::Error::Response`. The open dialog read only code 1 as
`Error::Cancelled`, and the save dialog read neither, wrapping both as
`Error::Save`, so dismissing ceditor's dialogs showed "open dialog failed" or
"save dialog failed". `cancel_or` in `dialog/file_chooser/mod.rs` now reads any
response error as `Error::Cancelled` for both dialogs; a portal that cannot
show a dialog fails the method call instead, which ashpd reports as a `Portal`
or `Zbus` error and stays a failure.

A save answer that names no location is `Error::Cancelled` too, as an open
answer already was, and the `rfd` save dialog returns `Error::Cancelled` when
nothing is chosen, as its open dialog did. Every save `Response` therefore has
a URL; `Response::url()` keeps upstream's `Option` signature.

`crates/ceditor/src/app/portal_dialog_tests.rs` drives both portal dialogs
against a fake `org.freedesktop.portal.FileChooser` on a private session bus.

# Menu rows show the pointer over what they can do

`Menu::mouse_interaction`, as an overlay and as its own popup surface,
answered `Idle` anywhere over an open menu, so an enabled row kept the arrow
where every other clickable row in cagents shows the pointer (cagents #4608).
It now asks the row beneath the pointer, visiting the rows `operate` does, and
shows the pointer over a row that can be pressed or a folder that opens a
submenu. A disabled row, an empty folder, a divider and the menu's own edge
keep the arrow.

`interaction::context_menu::tests::only_rows_that_do_something_show_the_pointer`
in `crates/cagents-ui-kit` covers it.

# Applications can read an open context menu

A context menu is an overlay, which iced's accessibility tree never reads, and
its rows are shared widgets with no names of their own (cagents #9687).
`menu_items` now names each row it makes and `Tree::named` names a custom one;
`ContextMenu::open_menus` lists the menus open now with their rows' names,
states, key bindings and bounds. cagents' menu surface makes its accessibility
nodes from it, each item described by its shortcut in words (cagents #4751).
`ContextMenu::activation` is the message a row sends, for the surface to publish
when a screen reader chooses that row's node.

`interaction::context_menu::tests::an_open_menu_reads_as_a_menu_of_its_items`
and `a_reader_chooses_an_item_of_an_open_menu` in `crates/cagents-ui-kit` cover
it.

# A screen reader can use a text field's own menu

The menu with Cut, Copy, Paste and Select All that `text_input`, `text_editor`
and `selectable_text` open had no accessibility nodes (cagents #9687). On
Wayland it is a popup, whose widget now makes them, as a modal menu so that the
popup holds the reader's focus. Elsewhere it is an overlay over the window,
which only the widget that opened it can speak for: `text_editor` and
`selectable_text` add the menu's nodes to their own, and `text_input`, which has
no nodes, gives them to the widget around it with `TextInput::open_menu_nodes`,
as cagents' field does. Either menu does what a reader chooses in it.

`a_reader_reads_a_fields_open_menu_and_chooses_from_it` and
`a_reader_reads_the_open_menu_of_selectable_text_and_copies_from_it` in
`crates/cagents-ui-kit/src/ui_controls/editable.rs` cover the overlay, and the
nodes and choices both kinds share. No test opens the popup.

# Applications hear that Tab moved the focus

`keyboard_nav::Action::FocusNext` and `FocusPrevious` moved the focus with
iced's operation and told nobody, so Tab could reach a control outside the
visible part of a list with the list left where it was (cagents #2652).
`Application::on_focus_step` returns a task to run once the focus has moved,
none by default. cagents and ceditor return
`cagents_ui_kit::interaction::reveal_focused`, which scrolls every list around
the focused control to it.

# Command edits by the line on macOS

`text_input` knew Option for words on macOS and nothing for Command, so
Cmd+Left and Cmd+Right moved by one character and Cmd+Backspace deleted one.
Command and a sideways arrow now go to the ends of the text, and Command with
Backspace or Delete deletes up to them, as iced's own `text_input` does.

# A button with no content layout raises no overlay

`Button::overlay` unwrapped its content's layout, although `Button::draw`
already returns when there is none. A layout made for another widget now costs
the overlay for that frame instead of the application. The known cause is
fixed in `vendor/iced-runtime/README.cagents.md`, "An overlay is drawn with its
own layout".

# Translations are embedded in debug builds too

`rust-embed` puts a crate's files in a release build, but in a debug build only
the absolute path of their directory, to read them from when the program runs.
That path is part of the crate's hash, so where a build generates code, each
slot's libcosmic differed from every other's and the unit store
(`docs/development.md`, "Compiled units shared between slots") could share
neither it nor any crate built on it, which is every UI crate. A program also
panicked on its first libcosmic text once the directory it was built in was
gone. Debug builds now embed the translations as release builds do, with
`debug-embed`. `deterministic-timestamps` leaves out the files' modification
times, which differ between checkouts and which nothing reads. `build.rs`
watches the directory, as rustc reports only the files it embedded. Builds for
macOS still name the checkout, through the bundled icons.

# A hidden field's menu copies nothing

`text_input` refused Ctrl+C and Ctrl+X while its value was hidden, but its
context menu still offered Copy and Cut, which put the value itself on the
clipboard. `TextInput::selected_text` now answers `None` for a hidden field, and
the Wayland popup asks it too instead of reading the selection itself, so
neither menu offers them. A field showing its value copies as before.

`ui_controls::editable::tests::a_hidden_fields_menu_has_nothing_to_copy` in
`crates/cagents-ui-kit` covers it.

# Text is not dragged out of a text input

On Linux a press inside `text_input`'s selection prepared a drag. Moving 20 px
deleted the selected text and told the application so before any target had
taken it, and a drag that was cancelled, refused or dropped outside never put it
back. Pressing in a field that opens with everything selected, to select part of
it, emptied the field; that press was not remembered either, so a double click
there placed the caret instead of selecting the word. The drag source is gone,
with the options, drag icon and state that served only it: a press inside a
selection starts a new one, as it already did on other platforms. Selected text
can no longer be dragged from a field into another application; copying it and
the primary selection still carry it there.

A field still takes dropped text. The drop went only to `on_paste`, so a field
with `on_input` alone showed the text until its next rebuild and lost it. It now
goes the way a paste does. A field accepts a copy rather than a move, since the
source of a move deletes its text, and a field that cannot be edited is no
destination.

`a_drag_inside_selected_text_selects_part_of_it_and_removes_nothing`,
`a_double_click_in_selected_text_takes_the_word_under_it` and
`text_dropped_on_a_field_reaches_the_application_as_a_copy` in
`crates/cagents-ui-kit/src/ui_controls/editable.rs` cover it.

# Shift+Delete cuts from a text input once

Shift+Delete cut the selection from a copy of the value and then went on to
Delete, which removed one character from the whole value and won. Ctrl+X with
nothing selected removed the character after the caret. Both now cut the
selection and stop, or do nothing without one. A hidden field still refuses to
cut, and Shift+Delete still deletes there.

`shift_delete_and_ctrl_x_cut_the_selection_once_and_nothing_without_one` in
`crates/cagents-ui-kit/src/ui_controls/editable.rs` covers it.

# Selectable text is a Tab stop only where asked

`SelectableText::focus_stop` passes on to iced's `Text::focus_stop`
(`vendor/iced-core/README.cagents.md`, "Focus stops"), which is off by default.
The ring of text focused from the keyboard is drawn 3 px outside it: around the
text's own bounds it ran through the first and last letters. A scrollable the
text fills cuts the ring at its edge.

`a_questions_words_are_no_stop_and_are_named_once_clicked` in
`crates/cagents-ui/src/app/chat_ui/request_keys.rs` covers the default.

# A double click takes one word in a text input

A double click on the outer half of a word's first or last letter put the caret
on the word's edge, and the selection then reached past that edge to the word
beside it. `Value::word_at` now asks cosmic-text for the bounds it gives a word
selection in a text editor, so a field and an editor select the same word (see
`vendor/cosmic-text/LOCAL_CHANGES.md`). As there, punctuation is no word of its
own. Moving and deleting by word are unchanged.

`a_double_click_in_a_field_takes_only_the_word_under_it` in
`crates/cagents-ui-kit/src/ui_controls/editable.rs` covers it.

# Window shortcuts act only without other modifiers

`keyboard_nav` moved the focus on Tab with Alt or Super held, and toggled the
window's maximized state on F11 with any modifier, so Alt+Tab switched
workspace and moved the focus too, and a shortcut bound to Shift+F11 or
Ctrl+F11 also maximized the window. `keyboard_nav::action` now decides each
press: Tab, Shift+Tab, Escape and F11 act only on their own, and Ctrl+F only
with Ctrl alone. Ctrl+Tab is left to the application, as before. Caps Lock is
ignored.

`tab_moves_the_focus_alone_or_with_shift_and_ctrl_tab_only_switches_tabs` and
`libcosmic_shortcuts_ignore_chords_with_other_modifiers` in
`crates/cagents-ui-kit/src/tab_history.rs` cover every combination.

# An application sets its scale before its window opens

`Core::set_scale_factor` is public. Upstream sets it from `app::Settings`, which
an application that opens its own window doesn't pass. Set by `Action::ScaleFactor`
instead, it can come after the window is created, whose first size is then told
at a scale of 1.

# Disabled text inputs are not focus stops

`TextInput::diff` clears focus when both `on_input` is `None` and
`manage_value` is false, yet `TextInput::operate` still exposed the input as a
focus stop. Tab and Shift+Tab therefore landed on the disabled input, lost
focus on the next diff, and wrapped back to the first control in the window,
leaving controls after it unreachable by forward Tab. `TextInput::operate` now
reports a disabled input through a `PassedOver` wrapper whose
`Focusable::is_focus_stop` is false (matching `Button::operate`), so keyboard
traversal passes over it while other operations still locate it.

`ui_controls::editable::tests::disabled_text_input_is_passed_over_by_tab_traversal`
in `crates/cagents-ui-kit` covers forward and reverse traversal across a
disabled text input with rebuild diffs between steps.

# A window follows the desktop's theme from its first frame

`app::run` makes the desktop's theme the active one before it makes a `Core`.
An application that opens its own window can't reach that theme, so it started
as stock COSMIC dark, and `Core::system_theme` said the same until the config
watcher told it otherwise. `theme::start_from` does it for them.

The watcher tells of the theme only once. An `Action::AppThemeChange` asking
for the system's theme carried a copy made when it was sent, so one still on
its way when the watcher spoke put the earlier theme back for good. It now
applies the theme `Core` last heard of.

`a_window_keeps_the_desktop_theme_it_is_told_of_while_it_starts` and
`a_window_follows_a_desktop_that_saved_no_theme` in
`crates/cagents-ui-kit/src/window_system.rs` cover both.

# An application chooses its interface font

`config::set_interface_font_family` sets the family `font::default` and the
faces derived from it use. Upstream takes the family only from the desktop's
toolkit settings, which replace `COSMIC_TK` whenever they change, so a font an
application wrote there would be lost, and one it set on its own text alone
would leave the toolkit's buttons and menus in another.

`the_interface_font_is_the_toolkits_too` in
`crates/cagents-ui-kit/tests/typography.rs` covers it.

# Popovers that open beside their control

`widget::popover::Position` has `BelowEnd { gap, room }`: below the content with
their trailing edges aligned, or above it where the room below is short, and
never over it. Upstream's `Bottom` centres the popup and clamps it to the
window, so one at the end of a row hung past the row, and one near the foot of
the window covered the control that opened it. The kit's multi-select uses it.

`it_opens_under_the_value_at_its_right_and_above_where_there_is_no_room` in
`crates/cagents-ui-kit/src/ui_controls/multi_select/tests.rs` covers it.

# A scrollbar with no track

`widget::scrollable` and its `vertical` and `horizontal` keep `iced_widget`'s
default scrollbar, which cagents makes thin there, rather than one 8 wide, and
the default `style::iced::Scrollable` is `Minimal`, which draws no track. Every
scrollbar so looks like the one in the projects sidebar.
`the_default_scrollbar_is_the_apps` in `crates/cagents-ui-kit/src/design.rs`
covers both.

# One small switch that shows on any accent

`Toggler` drew 48 by 24 whatever its `size`, which it stored and never read, so
that setter is gone. The track is now 30 by 16, centred in a layout node of the
same 24 height: a press has as much room as before from top to bottom, and no
row changes height. A switch with no label no longer leaves its `spacing` empty
beside it.

Upstream's dark handle on a pale accent, or grey on grey, read as a hole. The
handle is now light in every theme. The accent is deepened, in its own hue, to
where the handle shows on it by 3:1 (4.5:1 in high contrast) and the track
shows on its surface. High contrast also draws the track's border, which the
widget ignored.

It is changed here rather than in a widget of the application's own because the
input, focus, animation and accessibility stay as they are, and the toolkit's
own settings rows get the same switch.

`the_switch_shows_on_every_theme_and_accent` and
`a_switch_is_small_and_keeps_its_rows_height` in
`crates/cagents-ui-kit/src/ui_controls/field.rs` cover it.

# Single-line `TextInput` editing, word boundaries, Tab focus, and Undo/Redo

- `Value::previous_start_of_word` and `next_end_of_word` delegate to
  `cosmic_text::{previous_word_boundary, next_word_boundary}`, matching
  multi-line editors on punctuation runs, multiple spaces, and line breaks in
  `keeps_lines` fields.
- Pressing `Tab` or `Ctrl+Tab` on a regular `TextInput` without `on_tab` no
  longer sets `state.is_read_only = true` (which previously locked typing and
  `Ctrl+Backspace` while the field remained focused); only `is_editable_variant`
  toggles read-only mode on plain `Tab`/`Escape`.
- Clipboard, Enter, Escape, Backspace, and Delete chords require exact modifiers;
  `Delete` always syncs `state.tracked_value`; no-op boundary deletes skip
  redundant `on_input`; multi-char compose/emoji text is preserved; `Ctrl+Left`/
  `Ctrl+Right` in masked (`is_secure`) fields jump to the ends.
- Non-secure `TextInput` keeps a bounded per-field Undo/Redo history (`Ctrl+Z`,
  `Ctrl+Shift+Z`, `Ctrl+Y`), cleared whenever external `value` or `is_secure`
  changes.

Covered by `ui_controls::editable::tests::single_line_fields_handle_word_deletion_punctuation_undo_masked_tab_and_keeps_lines`
in `crates/cagents-ui-kit`.
