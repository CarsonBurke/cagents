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
- Use words where there is room, and an icon alone only in a bar, with a tooltip.
- End a list row in one mark at most, the most pressing, with no words beside it.
  Its tooltip and accessible name say the rest.
- Keep yellow for what can't go on without the person, and for a loss to weigh
  before they confirm. Counts, work under way and states that ask nothing are
  quiet.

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
