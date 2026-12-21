import styles from "./home.module.css";

const icons = {
  Recent: "M8 3a9 9 0 1 1-5 8M3 4v6h6M12 7v5l3 2",
  Dashboards: "M3 3h7v8H3zM14 3h7v5h-7zM3 15h7v6H3zM14 12h7v9h-7z",
  Visualizers: "M3 20h18M5 16v-5M12 16V4M19 16V8",
  Investigations: "M17 10a7 7 0 1 1-14 0 7 7 0 1 1 14 0ZM16 16l5 5M7 10h2l1-3 2 6 1-3h1",
  Captures: "M4 3h11l5 5v13H4zM14 3v6h6M7 15h2l2-4 2 7 2-3h2",
  Machines: "M3 4h18v13H3zM8 21h8M12 17v4M6 8h4",
  Projects: "M2 5h8l2 3h10v12H2z",
  Live: "M2 12h5l3-9 4 18 3-9h5",
};

export type IconName = keyof typeof icons;

export function SymbolIcon(props: { name: IconName }) {
  return (
    <svg
      class={styles.icon}
      width="16"
      height="16"
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      stroke-width="1.6"
      stroke-linejoin="round"
      stroke-linecap="round"
      aria-hidden="true"
    >
      <path d={icons[props.name]} />
    </svg>
  );
}
