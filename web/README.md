# @kithara/player

Install the browser SDK with `npm install @kithara/player`. The package exports
the WebAssembly `AudioPlayer` class and its generated TypeScript declarations.
Use a browser with shared WebAssembly memory, Web Locks, Workers, and AudioWorklet.

## Serve the SDK

Use HTTPS or localhost. Set these response headers on the page and its assets
for cross-origin isolation (COOP and COEP).

```http
Cross-Origin-Opener-Policy: same-origin
Cross-Origin-Embedder-Policy: require-corp
```

Check that `window.crossOriginIsolated` is true. Serve `.wasm` as
`application/wasm` and `.js` as `text/javascript`. Enable CORS on remote audio.
If the site sets a content security policy, permit the Worker and AudioWorklet
blob URLs and WebAssembly compilation.

Keep the full `dist/` tree on the page origin. Preserve every filename and
the `snippets/` directory. The Worker imports `kithara-ffi.js` relative to its
snippet. The WASM module contains the processor for the AudioWorklet.
The host loads it through the device snippet.

## Vite and Webpack

Copy the package assets before the dev server starts and before each build.
For Vite, copy them to `public/kithara/`. Vite copies that tree into its build.

```sh
mkdir -p public/kithara
cp -R node_modules/@kithara/player/dist/. public/kithara/
```

Use these headers in the Vite config.

```js
const headers = {
  "Cross-Origin-Opener-Policy": "same-origin",
  "Cross-Origin-Embedder-Policy": "require-corp",
};
export default { server: { headers }, preview: { headers } };
```

For Webpack, use the same `headers` object and `copy-webpack-plugin` in the
Webpack config. Apply the same headers on the production server.

```js
import CopyPlugin from "copy-webpack-plugin";

export default {
  devServer: { headers },
  plugins: [new CopyPlugin({
    patterns: [{ from: "node_modules/@kithara/player/dist", to: "kithara" }],
  })],
};
```

Let the browser load the ES modules from the copied directory. Both bundlers
can use this TypeScript import. Adjust the URL for a site under a subpath.

```ts
const url = "/kithara/index.js";
const { AudioPlayer }: typeof import("@kithara/player") =
  await import(/* @vite-ignore */ /* webpackIgnore: true */ url);
```

For native ES modules, map `@kithara/player` to `/kithara/index.js` in an
import map and use `import { AudioPlayer } from "@kithara/player"`.
Load the SDK only in the browser. The module checks isolation and waits for
WASM initialization once. Use one URL for all imports.

## Playback

Create one player. Start playback from a user action. Call `tick()` on each
animation frame to process events. Stop the loop before you free the player.

```ts
const player = new AudioPlayer();
const button = document.querySelector("button")!;
const track = player.append(new URL("/track.mp3", location.href).href);
button.onclick = () => {
  player.select(track);
  player.play();
};

let frame = requestAnimationFrame(tick);
function tick() {
  player.tick();
  frame = requestAnimationFrame(tick);
}

function dispose() {
  button.onclick = null;
  cancelAnimationFrame(frame);
  player.stop();
  player.free();
}
```

## Pack from source

Use Node.js 20.1 or later, npm, and the workspace tools for the WASM build.
Run this command from the workspace root. Choose an empty output directory.

```sh
just tooling xtask wasm pack --output target/npm
```

The command installs TypeScript in `web/`. The `npm pack` hook builds the
typed SDK with the FFI Trunk config. The test installs that tarball offline,
checks the assets, and runs `tsc --noEmit` on an isolated consumer.
Only the checked tarball goes to the output directory. The command cannot
replace an existing tarball.

## Check playback from the tarball

1. In a separate Vite or Webpack app, run `npm install /path/to/player.tgz` with the generated archive path.
2. Copy the installed assets and set the headers as described above.
3. Serve a test file at `/track.mp3`. Add a button and the playback example to the app.
4. Open the production build on HTTPS or localhost. Check that `window.crossOriginIsolated` is `true`.
5. Click the button. Check that the Worker starts and the AudioWorklet loads without errors.
6. Confirm audible output and an increasing `player.currentTimeMs()` while the track plays.
