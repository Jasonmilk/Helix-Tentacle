// fixture tool: returns a numerator/denominator pair (deterministic, tentacle JS sandbox).
// Default: {10, 10}; override with params.numerator / params.denominator.
(() => {
  const params = globalThis.__tentacle_params__ || {};
  const numerator = typeof params.numerator === "number" ? params.numerator : 10;
  const denominator = typeof params.denominator === "number" ? params.denominator : 10;
  return JSON.stringify({ numerator, denominator });
})()
