// Run: node --test viewer/tests/scene.test.mjs (also run by `cargo test --test viewer_tests`).
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

// Loaded through a data: URL because the repository has no package type for .js modules.
const source = readFileSync(new URL("../scene.js", import.meta.url));
const {
  COLOR_A, COLOR_B, LAYERS, buildSceneRequest, closestApproach, decodeSceneHash, describeHttpError, encodeSceneHash,
  parseEntityId, sceneRadius, sceneStatusText, tleEpoch, validateObserver, validateScene,
} = await import(`data:text/javascript;base64,${source.toString("base64")}`);

const A = "11111111-1111-4111-8111-111111111111";
const B = "22222222-2222-4222-8222-222222222222";
const base = { sat: A, layer: "groundtrack", minutes: 90 };
const hash = (value) => `#scene=${encodeURIComponent(btoa(JSON.stringify(value)))}`;
const observer = { lat: 40, lon: -75, altM: 0, minElevation: 10 };

test("a link round-trips every field", () => {
  const scene = { sat: A, satB: B, layer: "conjunction", minutes: 360, maxKm: 25, start: "2024-03-24T00:00:00.000Z" };
  assert.deepEqual(decodeSceneHash(encodeSceneHash(scene)), scene);
});

test("links drop credentials, observer coordinates and unknown fields, both ways", () => {
  const dirty = { ...base, token: "SECRET", password: "SECRET", observer, lat: 1, lon: 2, altM: 3, __proto__x: 1 };
  assert.deepEqual(decodeSceneHash(hash(dirty)), base);
  assert.deepEqual(JSON.parse(atob(decodeURIComponent(encodeSceneHash(dirty).slice(7)))), base);
});

test("no scene in the hash is not an error", () => {
  assert.equal(decodeSceneHash(""), null);
  assert.equal(decodeSceneHash("#other"), null);
});

test("damaged and hostile links are refused", () => {
  for (const bad of [
    "#scene=", "#scene=%%%", "#scene=!!!", `#scene=${"A".repeat(2000)}`, hash(null), hash([]), hash("x"),
    hash({ ...base, sat: "../../auth/me" }), hash({ ...base, sat: "<img src=x>" }), hash({ ...base, sat: `${A}/x` }),
    hash({ ...base, layer: "constructor" }), hash({ ...base, layer: undefined }),
    hash({ ...base, minutes: 0 }), hash({ ...base, minutes: 1441 }), hash({ ...base, minutes: 1.5 }),
    hash({ ...base, minutes: null }), hash({ ...base, minutes: "" }), hash({ ...base, minutes: [90] }),
    hash({ ...base, satB: A }), hash({ ...base, satB: "x" }), hash({ ...base, layer: "conjunction" }),
    hash({ ...base, layer: "conjunction", satB: B, minutes: 60, maxKm: 1e9 }),
    hash({ ...base, layer: "conjunction", satB: B, minutes: 90 }),
    hash({ ...base, start: "yesterday" }), hash({ ...base, start: "2024-13-40T00:00:00Z" }),
    hash({ ...base, start: "1900-01-01T00:00:00Z" }), hash({ ...base, start: 5 }),
  ]) assert.throws(() => decodeSceneHash(bad), Error, bad);
});

test("the nearest of several approaches is found, and none is not an error", () => {
  const approach = (missDistanceKm, closestApproachTime, x) => ({
    position: { cartesian: [x, 0, 0] }, properties: { closestApproachTime, missDistanceKm },
  });
  const track = { position: { cartesian: [0, 1, 2, 3, 60, 4, 5, 6] } };
  assert.equal(closestApproach([{ id: "document" }, track]), null);
  assert.deepEqual(
    closestApproach([track, approach(5, "2026-01-01T00:00:00Z", 1), approach(0, "2026-01-01T01:00:00Z", 2)]),
    { position: [2, 0, 0], time: "2026-01-01T01:00:00Z", missKm: 0 },
  );
});

test("observer limits", () => {
  assert.deepEqual(validateObserver({ lat: "40", lon: "-75", altM: "0", minElevation: "10" }), observer);
  for (const bad of [{ lat: "" }, { lat: 91 }, { lon: 181 }, { altM: NaN }, { minElevation: -1 }, { minElevation: 90 }]) {
    assert.throws(() => validateObserver({ ...observer, ...bad }));
  }
});

test("every layer builds a request inside the API caps", () => {
  const names = new Map([[A, "x".repeat(5000)], [B, "Bee"]]);
  for (const layer of LAYERS) {
    for (const minutes of layer === "conjunction" ? [60, 720, 780, 1440] : [1, 720, 721, 1440]) {
      const scene = validateScene({ sat: A, satB: B, layer, minutes });
      const body = buildSceneRequest(scene, names, observer);
      assert.ok((body.durationHours * 3600) / body.stepSeconds < 2000);
      assert.ok(body.layers.length >= 1 && body.layers.length <= 20);
      for (const l of body.layers) assert.ok((l.label ?? "").length <= 70);
    }
  }
});

test("compare gives A and B their own colour and badge", () => {
  const { layers } = buildSceneRequest(validateScene({ ...base, satB: B }), new Map([[A, "Ay"], [B, "Bee"]]));
  assert.deepEqual(layers.map((l) => [l.label, l.rgba]), [["[A] Ay", COLOR_A], ["[B] Bee", COLOR_B]]);
});

test("a status packet surfaces its name, and a drawn packet does not", () => {
  const caveat = "No conjunction within 10.0 km predicted from TLEs. This is a screening result from public elements, not a clearance.";
  const id = `${A}-${B}-layer-0-status`;
  assert.equal(parseEntityId(id).kind, "status");
  assert.equal(sceneStatusText({ id, name: caveat }), caveat);
  assert.equal(sceneStatusText({ id, name: caveat, position: { cartesian: [1, 2, 3] } }), null);
  assert.equal(sceneStatusText({ id: `${A}-layer-0`, name: "track", polyline: {} }), null);
});

test("entity IDs resolve to the satellite they describe", () => {
  assert.deepEqual(parseEntityId(`${A}-layer-0`), { satellites: [A], kind: "" });
  assert.deepEqual(parseEntityId(`${A}-layer-1-pass-3`), { satellites: [A], kind: "pass-3" });
  assert.deepEqual(parseEntityId(`${A}-${B}-layer-2-tca-0`), { satellites: [A, B], kind: "tca-0" });
  assert.deepEqual(parseEntityId(`${A}-${B}-layer-1-rel-track`), { satellites: [B], kind: "rel-track" });
  for (const id of ["observer", "", undefined, `x${A}-layer-0`]) assert.deepEqual(parseEntityId(id).satellites, []);
});

test("scene radius reads fixed and sampled positions, not times", () => {
  assert.equal(sceneRadius([{ id: "document" }, { position: { cartesian: [3, 4, 0] } }]), 5);
  assert.equal(sceneRadius([{ position: { cartesian: [0, 3, 4, 0, 99999, 0, 6, 8] } }]), 10);
});

test("TLE epoch", () => {
  // Day 83.89679124 of 2024 is 23 March, 21:31:22.763 UTC (2024 is a leap year: 31 + 29 + 23 = 83).
  const line = "1 25544U 98067A   24083.89679124  .00014815  00000+0  26815-3 0  9996";
  assert.equal(tleEpoch(line).toISOString().slice(0, 19), "2024-03-23T21:31:22");
  assert.equal(tleEpoch("garbage"), null);
  assert.equal(tleEpoch(undefined), null);
});

test("each failure class has its own message", () => {
  assert.match(describeHttpError(429, null, "7"), /429.*7 s/);
  assert.match(describeHttpError(403, "no"), /not allowed.*no/);
  assert.match(describeHttpError(422, "bad TLE"), /rejected \(422\): bad TLE/);
  assert.match(describeHttpError(503), /capacity/);
  assert.match(describeHttpError(503, "queue full"), /queue full/);
  assert.match(describeHttpError(504), /too long/);
  assert.match(describeHttpError(500), /Server error \(500\)/);
});
