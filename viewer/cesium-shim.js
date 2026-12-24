// Loaded before Cesium.js so the page can run without `unsafe-eval` in its CSP.
// Cesium bundles Knockout, which finds the global object with `(0, eval)("this")` while loading.
// Answer that one question; refuse everything else (the CSP would block it anyway).
globalThis.eval = (code) => {
  if (code === "this") return globalThis;
  throw new EvalError("eval is disabled in the viewer");
};
