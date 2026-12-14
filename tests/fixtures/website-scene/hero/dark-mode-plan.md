# Dark mode for charts and tables

1. Move chart colors into `theme/tokens.ts`, with a dark value for each.
2. Read them through `useTheme()` in `LineChart`, `BarChart` and `DataTable`.
3. Follow the system setting, with an override in **Settings → Appearance**.
4. Add Storybook stories for both themes and update the visual snapshots.
