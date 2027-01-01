import Icon, { type IconName } from "./Icon";
import "./StatusIcon.css";

export type StatusTone = "question" | "info" | "success" | "warning" | "error";

// Each tone has a shape of its own, so the colour is never the only sign.
const TONE_ICONS: Record<StatusTone, IconName> = {
  question: "question",
  info: "info",
  success: "check-circle",
  warning: "warning",
  error: "warning-circle",
};

interface StatusIconProps {
  tone: StatusTone;
}

/** The mark that leads a message and says what kind it is. The message's own words carry the meaning. */
export default function StatusIcon(props: StatusIconProps) {
  return <Icon name={TONE_ICONS[props.tone]} size={18} class={`status-icon status-icon-${props.tone}`} />;
}
