import "@fontsource/ibm-plex-sans/latin-400.css";
import "@fontsource/ibm-plex-sans/latin-600.css";
import "@fontsource/ibm-plex-sans/latin-700.css";
import "@fontsource/jetbrains-mono/latin-400.css";
import "./styles/palette.css";
import "./styles/semantic.css";
import "./styles/density.css";
import "./styles/base.css";
import { render } from "@solidjs/web";

import { App } from "./App";
import { applyPrefs } from "./prefs";

applyPrefs();

const root = document.querySelector("#root");
if (root) {
  render(() => <App />, root);
}
