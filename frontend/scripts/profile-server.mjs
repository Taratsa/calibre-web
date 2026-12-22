// Run the interpreted Astro SSR build under Bun's CPU profiler.
// Bun writes --cpu-prof only on a normal exit, not on the default signal termination, so turn
// Ctrl-C/SIGTERM into process.exit(0) to flush the profile when the server is stopped.
for (const signal of ['SIGINT', 'SIGTERM']) {
  process.on(signal, () => process.exit(0));
}
await import('../dist/server/entry.mjs');
