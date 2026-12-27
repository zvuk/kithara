/// <reference lib="esnext.disposable" preserve="true" />

import init, { checkRuntime } from "./kithara-ffi.js";

const runtime = checkRuntime();
if (!runtime.ok) {
  throw new Error(`Kithara requires HTTPS and cross-origin isolation. ${runtime.reason}`);
}

await init();

export { AudioPlayer } from "./kithara-ffi.js";
