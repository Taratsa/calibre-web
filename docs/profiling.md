# Profiling recipes

Development-only measurements. Never profile against the live `library/` or live `app.db`
(`app.db` holds password hashes); the Rust recipe uses temporary copies.

## Frontend bundle (Vite visualizer)

`rollup-plugin-visualizer` is loaded only when `ANALYZE=1` (`frontend/astro.config.ts`):

```bash
cd frontend
bun run analyze          # ANALYZE=1 astro build
```

This writes `dist/client/bundle-stats.html` and `dist/server/bundle-stats.html` (gzip and brotli
sizes included). Normal `bun run build` is unchanged. The report covers the Astro client graph,
including the pdf.js reader chunk; `public/static/js/libs/readium.js` (separate Vite build) and
`public/pdfjs/` (copied assets) are outside it.

## Frontend SSR CPU (Bun)

The production container runs the ahead-of-time `server-aot` binary, which cannot be profiled
with `--cpu-prof`. Build and profile the interpreted server instead:

```bash
cd frontend
bun run build
BACKEND_URL=http://127.0.0.1:8084 bun run profile:server
# send requests, then Ctrl-C; profiles/ gets .cpuprofile files and markdown summaries
```

`profile:server` sets `HOST=127.0.0.1` and `PORT=4321` unless overridden, and stops the process
to flush the profile. Open `.cpuprofile` in Chrome DevTools or speedscope; the generated `.md` is
grep-friendly. `frontend/profiles/` is git-ignored.

## Rust backend CPU (samply)

Build a scratch debug-symbol release binary and run it against consistent copies of `app.db` and
`metadata.db`:

```bash
scripts/profile-rust.sh
# send requests to http://127.0.0.1:8084, then Ctrl-C to stop and open the profile
```

Requires `samply` (`cargo install --locked samply`) and `python3` for SQLite backups. On Linux,
samply needs `kernel.perf_event_paranoid <= 1` (temporary: `sudo sysctl
kernel.perf_event_paranoid=1`) or `CAP_PERFMON`. When the host cannot provide that permission and
the `calibre-web:local` image exists, the script automatically runs samply inside a privileged
root container on the host network; set `SAMPLY_DOCKER=1` to force container mode,
`SAMPLY_DOCKER=0` to force host mode, or `SAMPLY_DOCKER_IMAGE` to use another image. In container
mode the profile is saved to `$SAMPLY_OUTPUT` (default `~/.cache/pustaka-profile/profile.json.gz`);
open it with `samply load <file>`. Stop the profiled server with Ctrl-C or the `docker exec`
command the script prints (it signals the target process through `/proc`, because the runtime image
has no `pkill`).

The script builds into `$PUSTAKA_PROFILE_DIR` (default `~/.cache/pustaka-profile`) with
`CARGO_PROFILE_RELEASE_DEBUG=line-tables-only`, `CARGO_PROFILE_RELEASE_STRIP=none` and
`-C force-frame-pointers=yes`. It points the copied `app.db` at the copied `metadata.db`, disables
Umami (`UMAMI_URL=off`), enables debug spans and span-close timing (`RUST_LOG=taratsa_backend=debug`,
`RUST_LOG_TIMING=1`), and deletes the scratch databases on exit. `--no-build` reuses the scratch
binary.
