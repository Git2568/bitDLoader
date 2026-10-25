import { HugeiconsIcon } from "@hugeicons/react";
import {
  Activity03Icon,
  Add01Icon,
  ArrowRight01Icon,
  ArrowRight02Icon,
  Cancel01Icon,
  Delete02Icon,
  Download01Icon,
  Folder01Icon,
  Home01Icon,
  InformationCircleIcon,
  Link01Icon,
  PauseIcon,
  PlayIcon,
  RefreshIcon,
  Settings02Icon,
  ShieldCheckIcon,
  Tick02Icon,
  ToolsIcon,
} from "@hugeicons/core-free-icons";
import type { CSSProperties } from "react";

const icons = {
  download: Download01Icon,
  home: Home01Icon,
  folder: Folder01Icon,
  arrow: ArrowRight02Icon,
  plus: Add01Icon,
  close: Cancel01Icon,
  check: Tick02Icon,
  link: Link01Icon,
  pause: PauseIcon,
  play: PlayIcon,
  shield: ShieldCheckIcon,
  activity: Activity03Icon,
  refresh: RefreshIcon,
  trash: Delete02Icon,
  info: InformationCircleIcon,
  chevron: ArrowRight01Icon,
  settings: Settings02Icon,
  tools: ToolsIcon,
};

export default function Icon({ name, size = 20, className, style }: { name: keyof typeof icons; size?: number; className?: string; style?: CSSProperties }) {
  return (
    <HugeiconsIcon
      icon={icons[name]}
      size={size}
      color="currentColor"
      strokeWidth={1.7}
      aria-hidden="true"
      focusable="false"
      className={className}
      style={style}
    />
  );
}
