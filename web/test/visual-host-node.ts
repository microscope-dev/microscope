import { readFileSync } from "node:fs";
import path from "node:path";

import { setVisualHostBytes } from "../src/visualize/host";

const bytes = readFileSync(path.join(import.meta.dirname, "../generated/visual-host.wasm"));
setVisualHostBytes(bytes);
