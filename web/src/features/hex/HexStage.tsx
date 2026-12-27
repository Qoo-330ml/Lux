import "./hex-theme.css";
import type { ReactNode } from "react";

export type HexStageProps = {
  children: ReactNode;
  variant?: "plain" | "grouped" | "portal";
  className?: string;
};

export function HexStage({ children, variant = "grouped", className }: HexStageProps) {
  const classes = [
    "lux-hex-stage",
    variant === "grouped" ? "hg-settings-stage" : "",
    variant === "portal" ? "is-portal" : "",
    className ?? "",
  ]
    .filter(Boolean)
    .join(" ");

  return <div className={classes}>{children}</div>;
}
