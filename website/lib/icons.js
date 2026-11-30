// Line icons on a 16-unit grid, drawn like the home page's fact icons: 1.4
// strokes with round ends, in the current colour.
const ICONS = {
  chat: `<path d="M2.5 3.75c0-.7.55-1.25 1.25-1.25h8.5c.7 0 1.25.55 1.25 1.25v6c0 .7-.55 1.25-1.25 1.25H7l-3 2.5V11h-.25c-.7 0-1.25-.55-1.25-1.25z" /><path d="M5.25 5.75h5.5M5.25 8h3.5" />`,
  accounts: `<circle cx="6" cy="5.5" r="2.25" /><path d="M1.75 13.25c.4-2.2 2.1-3.5 4.25-3.5s3.85 1.3 4.25 3.5" /><path d="M10.5 3.4a2.25 2.25 0 0 1 0 4.2M12 9.9c1.2.5 2 1.6 2.25 3.35" />`,
  editor: `<path d="M9.25 1.75H4.5c-.7 0-1.25.55-1.25 1.25v10c0 .7.55 1.25 1.25 1.25h7c.7 0 1.25-.55 1.25-1.25V5.25z" /><path d="M9.25 1.75v3.5h3.5" /><path d="m6.5 8.25-1.5 1.5 1.5 1.5M9.5 8.25l1.5 1.5-1.5 1.5" />`,
  terminal: `<rect x="1.5" y="2.5" width="13" height="11" rx="1.5" /><path d="m4.5 6 2 2-2 2M8.5 10.5h3" />`,
  worktrees: `<circle cx="4.5" cy="3.5" r="1.5" /><circle cx="4.5" cy="12.5" r="1.5" /><circle cx="11.5" cy="5.5" r="1.5" /><path d="M4.5 5v6M11.5 7c0 2.5-2 3.5-7 4" />`,
  review: `<rect x="2" y="1.75" width="12" height="12.5" rx="1.5" /><path d="M5 5.25h3M6.5 3.75v3M5 10.5h3" /><path d="M10.25 5.25h.01M10.25 10.5h.01" />`,
  devices: `<rect x="1.5" y="2" width="13" height="5" rx="1.25" /><rect x="1.5" y="9" width="13" height="5" rx="1.25" /><path d="M4.5 4.5h.01M4.5 11.5h.01M8 4.5h3.5M8 11.5h3.5" />`,
  cli: `<path d="M2.5 4.5 5.5 8l-3 3.5M7.5 11.5h6" />`,
  agents: `<rect x="1.5" y="2.5" width="13" height="11" rx="1.5" /><path d="M6 2.5v11M10.25 2.5v11" />`,
  phone: `<rect x="4" y="1.5" width="8" height="13" rx="1.5" /><path d="M7 12h2" />`,
  chevron: `<path d="m4 6 4 4 4-4" />`,
  menu: `<path d="M2.5 4.5h11M2.5 8h11M2.5 11.5h11" />`,
  close: `<path d="m3.5 3.5 9 9M12.5 3.5l-9 9" />`,
};

export function icon(name, className = "icon") {
  if (!ICONS[name]) throw new Error(`there is no ${name} icon`);
  return `<svg class="${className}" viewBox="0 0 16 16" aria-hidden="true"><g fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round">${ICONS[name]}</g></svg>`;
}
