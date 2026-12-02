import "@fontsource/ibm-plex-sans/400.css";
import "@fontsource/ibm-plex-sans/600.css";
import "@fontsource/jetbrains-mono/400.css";
import "../src/styles/palette.css";
import "../src/styles/semantic.css";
import "../src/styles/density.css";
import "../src/styles/base.css";
import { afterEach } from "vitest";

import { clearToasts } from "../src/ui/Toast";
import { cleanup } from "./render";

afterEach(() => {
  cleanup();
  clearToasts();
  localStorage.clear();
  delete document.documentElement.dataset.theme;
  delete document.documentElement.dataset.density;
});
