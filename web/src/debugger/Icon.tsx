import { Icon } from "../ui/icons";

const paths = {
  play: "M4 2.5 13 8l-9 5.5Z",
  pause: "M5.5 3v10m5-10v10",
  next: "M2 8a6 6 0 0 1 11.5-1M10 7h4V3M7 12a1 1 0 1 0 2 0 1 1 0 1 0-2 0",
  into: "M8 2v7M4.5 5.5 8 9l3.5-3.5M7 13a1 1 0 1 0 2 0 1 1 0 1 0-2 0",
  out: "M8 9V2M4.5 5.5 8 2l3.5 3.5M7 13a1 1 0 1 0 2 0 1 1 0 1 0-2 0",
  restart: "M2.5 2.5v4h4M3 6a5.5 5.5 0 1 1 0 5",
  stop: "M3.5 3.5h9v9h-9z",
  back: "M10 3 5 8l5 5",
  forward: "M6 3l5 5-5 5",
  down: "m3 6 5 5 5-5",
  close: "m4 4 8 8m0-8-8 8",
  file: "M9 2H3.5v12h9V5.5ZM9 2v4h3.5M6 9h4m-4 2.5h3",
  folder: "M1.5 3h5l1.5 2h6.5v8h-13z",
  pin: "m6 2 8 8m-7-7-2 4-2 1 5 5 1-2 4-2M5.5 10.5 2 14",
  add: "M8 3v10M3 8h10",
  memory: "M3.5 3.5h9v9h-9zM6 1v2m4-2v2M6 13v2m4-2v2M1 6h2m-2 4h2m10-4h2m-2 4h2M7 7h2v2H7z",
  watchpoint: "M1 8Q8-2 15 8Q8 18 1 8ZM6 8a2 2 0 1 0 4 0 2 2 0 1 0-4 0",
  thread: "M2 4h8m3 0h1M2 8h2m3 0h7M2 12h6m3 0h3",
  task: "M1.5 8H5l2-5 3 10 1.5-5h3",
};

export function DebugIcon(props: { name: keyof typeof paths }) {
  return (
    <Icon>
      <path d={paths[props.name]} stroke-linejoin="round" />
    </Icon>
  );
}
