// Pure scene logic: no DOM, no Cesium, no network. Tested by viewer/tests/scene.test.mjs.

const UUID = "[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}";
const UUID_RE = new RegExp(`^${UUID}$`);
const ENTITY_RE = new RegExp(`^(${UUID})(?:-(${UUID}))?-layer-\\d+(?:-(.+))?$`);
const ISO_RE = /^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(\.\d+)?Z$/;

export const LAYERS = ["groundtrack", "illumination", "passes", "conjunction", "relativeMotion"];
export const COLOR_A = [0, 229, 255, 255];
export const COLOR_B = [255, 145, 0, 255];

const HASH_PREFIX = "#scene=";
const MAX_HASH_LENGTH = 1024;
const MAX_LABEL_NAME = 60;

/** Layers that only make sense between two satellites. */
export const needsPair = (layer) => layer === "conjunction" || layer === "relativeMotion";

function number(value, min, max, what) {
  const n = typeof value === "string" && value.trim() !== "" ? Number(value) : value;
  if (typeof n !== "number" || !Number.isFinite(n) || n < min || n > max) {
    throw new Error(`${what} must be a number from ${min} to ${max}.`);
  }
  return n;
}

/**
 * Validates a scene from the form or from a deep link and returns only the known fields.
 * Anything else in the input, including credentials or observer coordinates, is dropped.
 */
export function validateScene(input) {
  if (!input || typeof input !== "object") throw new Error("The scene is not an object.");
  const uuid = (value, what) => {
    const id = typeof value === "string" ? value.toLowerCase() : "";
    if (!UUID_RE.test(id)) throw new Error(`${what} is missing or is not a satellite ID.`);
    return id;
  };
  if (!LAYERS.includes(input.layer)) throw new Error("Unknown layer type.");
  const scene = {
    sat: uuid(input.sat, "Satellite A"),
    layer: input.layer,
    minutes: number(input.minutes, 1, 1440, "Minutes"),
  };
  if (!Number.isInteger(scene.minutes)) throw new Error("Minutes must be a whole number.");
  if (input.satB !== undefined || needsPair(scene.layer)) {
    scene.satB = uuid(input.satB, "Satellite B");
    if (scene.satB === scene.sat) throw new Error("Satellites A and B must be different.");
  }
  if (scene.layer === "conjunction") {
    // The API screens in whole hours, so anything else could report an encounter outside the scene.
    if (scene.minutes % 60) throw new Error("Conjunction scenes need whole hours (60, 120, … 1440 minutes).");
    scene.maxKm = number(input.maxKm ?? 10, 0.1, 1000, "Miss distance");
  }
  if (input.start !== undefined) {
    const ms = typeof input.start === "string" && ISO_RE.test(input.start) ? Date.parse(input.start) : NaN;
    const year = new Date(ms).getUTCFullYear();
    if (!(year >= 1957 && year <= 2099)) throw new Error("Start must be a UTC time between 1957 and 2099.");
    scene.start = new Date(ms).toISOString();
  }
  return scene;
}

/** Observer for pass layers. Deliberately not part of the scene, so it cannot reach a link. */
export function validateObserver({ lat, lon, altM, minElevation }) {
  return {
    lat: number(lat, -90, 90, "Observer latitude"),
    lon: number(lon, -180, 180, "Observer longitude"),
    altM: number(altM, -500, 9000, "Observer altitude"),
    minElevation: number(minElevation, 0, 89, "Minimum elevation"),
  };
}

export function encodeSceneHash(scene) {
  return HASH_PREFIX + encodeURIComponent(btoa(JSON.stringify(validateScene(scene))));
}

/** `null` when the hash holds no scene; throws when it holds one that cannot be used. */
export function decodeSceneHash(hash) {
  if (!hash || !hash.startsWith(HASH_PREFIX)) return null;
  if (hash.length > MAX_HASH_LENGTH) throw new Error("The link is too long.");
  let parsed;
  try {
    parsed = JSON.parse(atob(decodeURIComponent(hash.slice(HASH_PREFIX.length))));
  } catch {
    throw new Error("The link is damaged.");
  }
  return validateScene(parsed);
}

/** Request body for `POST /v1/scenes`. `names` maps satellite ID to display name. */
export function buildSceneRequest(scene, names, observer) {
  const { sat: a, satB: b, layer } = scene;
  const label = (id) => {
    const name = [...(names.get(id) || id)].slice(0, MAX_LABEL_NAME).join("");
    return b ? `[${id === a ? "A" : "B"}] ${name}` : name;
  };
  const track = (id) => ({
    type: "groundtrack", satelliteId: id, label: label(id), rgba: id === a ? COLOR_A : COLOR_B,
  });
  const satellites = b ? [a, b] : [a];
  let layers;
  if (layer === "illumination") {
    layers = satellites.map((id) => ({ type: "illumination", satelliteId: id, label: label(id) }));
  } else {
    layers = satellites.map(track);
    if (layer === "passes") {
      const { minElevation, ...location } = observer;
      layers.push(...satellites.map((id) => ({
        type: "passes", satelliteId: id, label: label(id), observer: location, minElevation,
      })));
    } else if (layer === "conjunction") {
      layers.push({ type: "conjunction", primaryId: a, secondaryId: b, maxDistanceKm: scene.maxKm });
    } else if (layer === "relativeMotion") {
      // This layer draws B's track itself.
      layers = [track(a), { type: "relativeMotion", primaryId: a, targetId: b, label: label(b) }];
    }
  }
  return {
    ...(scene.start ? { start: scene.start } : {}),
    durationHours: scene.minutes / 60,
    // Under the API's 2,000 samples per track for the whole 24 h range.
    stepSeconds: scene.minutes <= 720 ? 30 : 60,
    layers,
  };
}

/** Which satellites a scene entity describes, read from its server-assigned ID. */
export function parseEntityId(id) {
  const m = ENTITY_RE.exec(id || "");
  if (!m) return { satellites: [], kind: "" };
  const [, first, second, kind = ""] = m;
  if (!second) return { satellites: [first], kind };
  const targetOnly = kind === "rel-track" || kind === "rel-marker";
  return { satellites: targetOnly ? [second] : [first, second], kind };
}

/** The nearest approach in a scene: { position: [x, y, z] in metres, time: ISO string, missKm }, or null. */
export function closestApproach(czml) {
  let nearest = null;
  for (const { position, properties } of czml) {
    if (!properties?.closestApproachTime || position?.cartesian?.length !== 3) continue;
    const { closestApproachTime: time, missDistanceKm: missKm } = properties;
    if (!nearest || missKm < nearest.missKm) nearest = { position: position.cartesian, time, missKm };
  }
  return nearest;
}

/** Largest distance from the Earth's centre, in metres, over every position in the document. */
export function sceneRadius(czml) {
  let max = 0;
  for (const { position } of czml) {
    const c = position?.cartesian;
    if (!Array.isArray(c)) continue;
    const [stride, offset] = c.length === 3 ? [3, 0] : [4, 1];
    for (let i = offset; i + 2 < c.length; i += stride) {
      max = Math.max(max, Math.hypot(c[i], c[i + 1], c[i + 2]));
    }
  }
  return max;
}

/** Epoch field of TLE line 1 (columns 19-32) as a Date, or `null` if it does not parse. */
export function tleEpoch(lineOne) {
  const m = /^(\d\d)([ \d]{3}\.\d+)/.exec((lineOne || "").slice(18, 32));
  if (!m) return null;
  const yy = Number(m[1]);
  const day = Number(m[2]);
  if (!(day >= 1 && day < 367)) return null;
  return new Date(Date.UTC(yy < 57 ? 2000 + yy : 1900 + yy, 0, 1) + (day - 1) * 86_400_000);
}

/**
 * Text of a packet that draws nothing (no position, polyline or ellipsoid).
 * Those packets carry the server's screening result, including the "not a clearance" caveat.
 * Returns null when the packet is something to draw.
 */
export function sceneStatusText(packet) {
  if (!packet || packet.position || packet.polyline || packet.ellipsoid) return null;
  return typeof packet.name === "string" ? packet.name : "";
}

/** User-facing text for a failed API response. `detail` is the server's own message, if any. */
export function describeHttpError(status, detail, retryAfter) {
  const seconds = Number(retryAfter);
  const wait = retryAfter && Number.isFinite(seconds) ? ` Try again in ${seconds} s.` : " Try again shortly.";
  const because = detail ? `: ${String(detail).slice(0, 300)}` : ".";
  if (status === 403) return `Your account is not allowed to do this (403)${because}`;
  if (status === 404) return `Not found (404)${because}`;
  if (status === 429) return `Too many requests (429)${because}${detail ? "." : ""}${wait}`;
  if (status === 503) return `The server is at capacity (503)${because}${wait}`;
  if (status === 504) return "The calculation took too long (504). Try a shorter window.";
  if (status >= 500) return `Server error (${status})${because}`;
  return `Request rejected (${status})${because}`;
}
