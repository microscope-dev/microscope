import type { JSX } from "@solidjs/web";

/** Inline icons, so they never depend on a font having the glyph. Decorative: name the control. */
export function Icon(props: { children: JSX.Element }) {
  return (
    <svg
      width="16"
      height="16"
      viewBox="0 0 16 16"
      fill="none"
      stroke="currentColor"
      stroke-width="1.5"
      stroke-linecap="round"
      aria-hidden="true"
    >
      {props.children}
    </svg>
  );
}

export const BookmarkIcon = () => (
  <Icon>
    <path d="M4 2h8v12l-4-3-4 3Z" />
  </Icon>
);

export const PencilIcon = () => (
  <Icon>
    <path d="M2 11l9-9 3 3-9 9H2ZM9 4l3 3" />
  </Icon>
);

export const MenuIcon = () => (
  <Icon>
    <path d="M2.5 4h11M2.5 8h11M2.5 12h11" />
  </Icon>
);

export const SearchIcon = () => (
  <Icon>
    <circle cx="7" cy="7" r="4.25" />
    <path d="m10.25 10.25 3.25 3.25" />
  </Icon>
);

export const SettingsIcon = () => (
  <Icon>
    <path d="M2.5 4.5h7M12.5 4.5h1M2.5 11.5h1M6.5 11.5h7" />
    <circle cx="11" cy="4.5" r="1.5" />
    <circle cx="5" cy="11.5" r="1.5" />
  </Icon>
);

/** A panel with its left column marked, for folding the sidebar. */
export const SidebarIcon = () => (
  <Icon>
    <path d="M2.5 3h11v10h-11ZM6 3v10" />
  </Icon>
);
