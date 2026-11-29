// A small hand-drawn icon set (1.6px strokes on a 20px grid).
const PATHS: Record<string, string> = {
  home: "M3.5 9.2 10 4l6.5 5.2V16a1 1 0 0 1-1 1H12v-4.5H8V17H4.5a1 1 0 0 1-1-1Z",
  users: "M7.5 9.5a3 3 0 1 0 0-6 3 3 0 0 0 0 6ZM2.5 16.5c.6-2.6 2.6-4.2 5-4.2s4.4 1.6 5 4.2M13 4a2.6 2.6 0 0 1 0 5.2M14.6 12.4c1.5.5 2.5 1.9 2.9 4.1",
  play: "M6.5 4.2v11.6a.6.6 0 0 0 .9.5l9.2-5.8a.6.6 0 0 0 0-1L7.4 3.7a.6.6 0 0 0-.9.5Z",
  servers: "M3.5 4.5h13v4.2h-13zM3.5 11.3h13v4.2h-13zM6 6.6h.01M6 13.4h.01",
  code: "m7 6-4 4 4 4M13 6l4 4-4 4M11.2 4.5l-2.4 11",
  activity: "M2.5 10h3l2-5.5 4.5 11 2-5.5h3.5",
  settings: "M10 12.6a2.6 2.6 0 1 0 0-5.2 2.6 2.6 0 0 0 0 5.2ZM16.3 11.4l1.1.8-1.4 2.5-1.3-.4a6.2 6.2 0 0 1-1.6.9l-.3 1.4H9.9l-.3-1.4a6.2 6.2 0 0 1-1.6-.9l-1.3.4-1.4-2.5 1.1-.8a6 6 0 0 1 0-1.8l-1.1-.8 1.4-2.5 1.3.4c.5-.4 1-.7 1.6-.9l.3-1.4h2.9l.3 1.4c.6.2 1.1.5 1.6.9l1.3-.4 1.4 2.5-1.1.8a6 6 0 0 1 0 1.8Z",
  plus: "M10 4v12M4 10h12",
  minus: "M5 10h10",
  volume: "M4 8h3l4-3.5v11L7 12H4zM14 7.5a3.5 3.5 0 0 1 0 5M16.5 5a7 7 0 0 1 0 10",
  mute: "M4 8h3l4-3.5v11L7 12H4zM14.5 8l4 4M18.5 8l-4 4",
  music: "M8 14.5V5l8-1.5V13M8 14.5a2 2 0 1 1-4 0 2 2 0 0 1 4 0ZM16 13a2 2 0 1 1-4 0 2 2 0 0 1 4 0Z",
  musicOff: "M8 14.5V5l8-1.5V13M8 14.5a2 2 0 1 1-4 0 2 2 0 0 1 4 0ZM16 13a2 2 0 1 1-4 0 2 2 0 0 1 4 0ZM3 3l14 14",
  dot: "M10 8.5a1.5 1.5 0 1 0 0 3 1.5 1.5 0 0 0 0-3Z",
  search: "M9 15.5a6.5 6.5 0 1 0 0-13 6.5 6.5 0 0 0 0 13ZM14 14l3.5 3.5",
  x: "m5 5 10 10M15 5 5 15",
  check: "m4.5 10.5 3.5 3.5 7.5-8",
  chevronDown: "m5.5 8 4.5 4.5L14.5 8",
  chevronRight: "m8 5.5 4.5 4.5L8 14.5",
  star: "m10 3.2 2 4.3 4.6.5-3.4 3.2.9 4.6L10 13.5l-4.1 2.3.9-4.6L3.4 8l4.6-.5Z",
  stop: "M5.5 5.5h9v9h-9z",
  refresh: "M15.5 7.5A6 6 0 1 0 16 12M16 3.5v4h-4",
  copy: "M7.5 7.5h8v9h-8zM4.5 12.5v-9h8",
  trash: "M4 6h12M8 6V4h4v2M5.5 6l.8 10.2a1 1 0 0 0 1 .8h5.4a1 1 0 0 0 1-.8L14.5 6",
  edit: "M4 16h3l8.5-8.5-3-3L4 13Zm7-10.5 3 3",
  more: "M5 10h.01M10 10h.01M15 10h.01",
  file: "M5.5 2.5h6l3.5 3.5v11.5h-9.5zM11.5 2.5V6H15",
  bolt: "M11 2.5 4.5 11H10l-1 6.5L15.5 9H10Z",
  arrowUpRight: "M6 14 14 6M7.5 6H14v6.5",
  arrowRight: "M4 10h12M11 5l5 5-5 5",
  cpu: "M6 6h8v8H6zM8.5 2.5v3.5M11.5 2.5v3.5M8.5 14v3.5M11.5 14v3.5M2.5 8.5H6M2.5 11.5H6M14 8.5h3.5M14 11.5h3.5",
  memory: "M3 7h14v6.5H3zM6 13.5V16M10 13.5V16M14 13.5V16M6 9.5v1.5M10 9.5v1.5M14 9.5v1.5",
  wifi: "M3 8a10 10 0 0 1 14 0M5.5 10.8a6.4 6.4 0 0 1 9 0M8 13.5a2.8 2.8 0 0 1 4 0M10 16.2h.01",
  clock: "M10 17a7 7 0 1 0 0-14 7 7 0 0 0 0 14ZM10 6.5V10l2.5 1.5",
  shield: "M10 2.8 4 5v4.6c0 3.6 2.6 6.4 6 7.6 3.4-1.2 6-4 6-7.6V5Z",
  key: "M7 13a3.5 3.5 0 1 1 3.3-4.7L17 8.3V11h-2v2h-2.2l-1.3-1.3A3.5 3.5 0 0 1 7 13ZM6.5 9.6h.01",
  folder: "M2.5 5.5a1 1 0 0 1 1-1h4l1.5 2h7.5a1 1 0 0 1 1 1V15a1 1 0 0 1-1 1h-13a1 1 0 0 1-1-1Z",
  upload: "M10 13V3.5M6 7.5l4-4 4 4M3.5 13v3.5h13V13",
  external: "M11 3.5h5.5V9M16.5 3.5 9 11M14 12v4.5H3.5V6H8",
  grip: "M7.5 5h.01M12.5 5h.01M7.5 10h.01M12.5 10h.01M7.5 15h.01M12.5 15h.01",
  sandbox: "M3.5 6.5 10 3l6.5 3.5v7L10 17l-6.5-3.5ZM3.5 6.5 10 10l6.5-3.5M10 10v7",
  logout: "M8 4H4.5v12H8M12.5 6.5 16 10l-3.5 3.5M16 10H8",
  filter: "M3.5 5h13M6 10h8M8.5 15h3",
  terminal: "M3.5 4.5h13v11h-13zM6.5 8l2.5 2-2.5 2M10.5 12.5h3",
  link: "M8.5 11.5a3.5 3.5 0 0 0 5 0l2-2a3.5 3.5 0 0 0-5-5l-.8.8M11.5 8.5a3.5 3.5 0 0 0-5 0l-2 2a3.5 3.5 0 0 0 5 5l.8-.8",
  eye: "M2.5 10S5.2 4.5 10 4.5 17.5 10 17.5 10 14.8 15.5 10 15.5 2.5 10 2.5 10ZM10 12.4a2.4 2.4 0 1 0 0-4.8 2.4 2.4 0 0 0 0 4.8Z",
  lock: "M5 9h10v8H5zM7 9V6.5a3 3 0 0 1 6 0V9",
  sparkles: "M10 3v3M10 14v3M3 10h3M14 10h3M5.5 5.5l1.8 1.8M12.7 12.7l1.8 1.8M14.5 5.5l-1.8 1.8M7.3 12.7l-1.8 1.8",
};

const FILLED = new Set(["play", "starFill"]);

export function Icon({ name, size = 16, fill = false, className, style }: {
  name: keyof typeof PATHS | "starFill";
  size?: number;
  fill?: boolean;
  className?: string;
  style?: React.CSSProperties;
}) {
  const key = name === "starFill" ? "star" : name;
  const filled = fill || FILLED.has(name);
  return (
    <svg
      width={size}
      height={size}
      viewBox="0 0 20 20"
      fill={filled ? "currentColor" : "none"}
      stroke="currentColor"
      strokeWidth={1.6}
      strokeLinecap="round"
      strokeLinejoin="round"
      className={className}
      style={style}
      aria-hidden
    >
      <path d={PATHS[key]} />
    </svg>
  );
}

export type IconName = keyof typeof PATHS | "starFill";
