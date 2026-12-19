# kithara-source

Resolves local files, progressive URLs, and HLS URLs before decoder assembly.
The resolver owns HTTP response inspection and the file reservation handoff.
It retains the initial response so playback does not fetch the prefix twice.

`resolve_source` accepts the file owner's configuration. It returns the selected
protocol, a retained response or playlist, filtered request headers, and the file
reservation. The caller transfers these values to its selected stream.

Playback contracts and player state stay in `kithara-play`.
