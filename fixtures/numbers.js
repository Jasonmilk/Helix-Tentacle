// fixture tool: returns a numeric series (deterministic, tentacle JS sandbox).
// Default: 10 ascending numbers 1..=10; override with params.series.
(() => {
  const params = globalThis.__tentacle_params__ || {};
  const series = Array.isArray(params.series)
    ? params.series
    : Array.from({ length: 10 }, (_, i) => i + 1);
  return JSON.stringify({ series });
})()
