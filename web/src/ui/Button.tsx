import type { JSX } from "@solidjs/web";
import { omit } from "solid-js";

import styles from "./Button.module.css";

export type ButtonVariant = "default" | "primary" | "ghost" | "danger";

export type ButtonProps = JSX.ButtonHTMLAttributes<HTMLButtonElement> & { variant?: ButtonVariant };

export function Button(props: ButtonProps) {
  const rest = omit(props, "variant", "class");
  return (
    <button
      type="button"
      {...rest}
      class={[styles.button, styles[props.variant ?? "default"], props.class]}
    />
  );
}
