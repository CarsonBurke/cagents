# Design

Start from what the person needs to understand or do, not from how the backend is
built. Give each view one clear primary action, keep routine activity compact, and
make state, scope and recovery understandable. Internal prompts, skill
instructions and transport identifiers are not messages to the person.

Use iced and cosmic components and theming where they serve the interaction, and
build custom ones where they don't.

## Keep screens quiet

- At rest, show what a person reads or acts on now. What they need once a day
  appears under the pointer, in the right-click menu and in the palette, and
  nothing moves when it does.
- Show everything once: one button for an action and one place for a state per
  screen.
- Draw no accent-colored outlines. Selection and focus are soft fills with at most
  a faint neutral edge; solid accent is for the view's primary action.
- Give names the room first: nothing that could go away may truncate one.
- Put no explanation under a control whose name says it; the tooltip says why it is
  off. Show a number only where someone acts on it, in quiet text.
- End no action, destination or placeholder in an ellipsis: it means work under
  way or cut-off text.
- A space is what shows between two things, whoever leaves it. Where one of them
  already keeps room at its edge, as the title bar, the sidebar and the status bar
  do, add none to it. Leave as much above what a bar holds as below it.
- Stand a pane's contents on two lines at each side. Icons, headings and text with
  no icon start on one, and text beside an icon starts on the other. Marks and
  chevrons end on the line their headings' do. Judge an icon button by its glyph,
  not by the square it is pressed in. The pane keeps the room at its edge, once,
  and nothing in it adds its own.
- Build a row, or a line between rows, from `ui_controls` (`list_row`, `row_button`,
  `leading`, `file_line`, `among_rows`, `on_label_column`) and never from a padding
  that looks right: `design::list` holds the columns, and the `space` sizes say how
  big a gap is, not where a thing stands. In a popover, a list that scrolls
  beside a search or a button goes in `popover_parts`. A surface whose parts come
  from several modules has a test that lays them out and compares where they start.
- Use words where there is room, and an icon alone only in a bar, with a tooltip.
- End a list row in one mark at most, the most pressing, with no words beside it.
  Its tooltip and accessible name say the rest.
- Color something yellow or red only where that gets the point across, or gets the
  person's attention in a useful way. Yellow is for what can't go on without the
  person, and for a loss to weigh before they confirm. Red is for a failure they
  need to know about, and for a destructive action. This holds for text, icons,
  dots, borders, rings and meters alike.
- Everything else is ordinary or muted text that says what it is: a count, work
  under way, a setting that is off, an allowance running low, a busy processor, a
  closed pull request, a deleted file, a reason a button is off.
- Color one thing once: its mark or its words, not both, and not its border too.
  Where a row could show several, only the most pressing has the color.
- Red and green in a diff, its line counts, and the colors of code are notation,
  not a call for attention.

## Try the whole flow

Use the native app with realistic data: populated and empty, working and finished,
stale or failed, narrow and wide. Check keyboard focus, hover targets, scrolling
and transitions as well as the resting state.

Judge responsiveness with long conversations and several agents working. A spinner
or hover that freezes during unrelated updates is a defect even when tests pass, so
keep expensive work off the UI path. For changes to rendering, polling or data
preparation, compare frame stalls and resource use before and after on the same
workload.

When the embedded browser is unavailable, keep saved browser sessions as they are
and open their URLs in the system browser.

When feedback points at one instance of a problem, look for the same cause nearby
and fix it there too.

## Screenshots

Show Before and After as two columns with no text column beside them, which would
shrink the images, and describe the state beneath each pair. Use the same viewport,
scale, theme, data and state on both sides, and only the states the change affects.
[Native evidence](development.md#native-evidence) covers capturing them and
[Publishing screenshots](development.md#publishing-screenshots) covers the PR.
Use fixture data, so that no secret or private conversation is published, and look
at every image first: the publishing check finds identities, not secrets. Label a
mockup as one; it doesn't show that the app works.
