import "./kithara-ffi.js";

declare module "./kithara-ffi.js" {
  function checkRuntime():
    | { ok: true }
    | { ok: false; reason: string; waitingForReload: boolean };
}
