import "./styles/palette.css";
import "./styles/semantic.css";
import "./styles/themes.css";
import "./styles/density.css";
import "./styles/fonts.css";
import "./styles/base.css";
import { render } from "@solidjs/web";

import { App } from "./App";
import { applyPrefs } from "./prefs";

applyPrefs();

const root = document.querySelector("#root");
if (root) {
  render(() => <App />, root);
}
