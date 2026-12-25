// The JWT lives only in the in-memory session object: never written to browser storage, cookies, or the URL.
// Everything from the API or a link reaches the page as text nodes, never as markup.
import {
  COLOR_A, COLOR_B, buildSceneRequest, closestApproach, decodeSceneHash, describeHttpError, encodeSceneHash,
  needsPair, parseEntityId, sceneRadius, tleEpoch, validateObserver, validateScene,
} from "./scene.js";

const $ = (id) => document.getElementById(id);

// Longer than the server's own limit (5 s queue + 30 s compute), so its error normally arrives first.
const REQUEST_TIMEOUT_MS = 45_000;
const PAGE_SIZE = 100;

/** Signed-in state: { token, abort, expiry, globe, satellites, cursor, total, shown }. */
let session = null;
let composeCount = 0;
let inspectCount = 0;

// --- Small DOM helpers -----------------------------------------------------

function el(tag, text, className) {
  const node = document.createElement(tag);
  if (text !== undefined) node.textContent = text;
  if (className) node.className = className;
  return node;
}

function setStatus(text, isError = false) {
  $("status").textContent = text;
  $("status").classList.toggle("error", isError);
}

const utc = (date) => `${new Date(date).toISOString().slice(0, 19).replace("T", " ")} UTC`;

const fixed = (value, digits, unit) =>
  Number.isFinite(value) ? `${value.toFixed(digits)}${unit}` : "not provided";

// --- API -------------------------------------------------------------------

/** The session ended while a request was running; there is nothing left to report to the user. */
class SessionEnded extends Error {}

async function request(path, options, signal) {
  const timeout = AbortSignal.timeout(REQUEST_TIMEOUT_MS);
  const timedOut = () => new Error("The server did not answer in time. Try again.");
  let res;
  try {
    res = await fetch(path, { ...options, signal: signal ? AbortSignal.any([signal, timeout]) : timeout });
  } catch {
    throw timeout.aborted ? timedOut() : new Error("Cannot reach the server. Check the connection.");
  }
  const body = await res.json().catch(() => null);
  if (timeout.aborted) throw timedOut();
  if (!res.ok) {
    const error = new Error(describeHttpError(res.status, body?.error, res.headers.get("retry-after")));
    error.status = res.status;
    throw error;
  }
  if (body === null) throw new Error("The server sent an unreadable answer.");
  return body;
}

async function api(path, options = {}) {
  const current = session;
  if (!current) throw new SessionEnded();
  try {
    const body = await request(path, {
      ...options,
      headers: { ...options.headers, Authorization: `Bearer ${current.token}` },
    }, current.abort.signal);
    if (session !== current) throw new SessionEnded();
    return body;
  } catch (e) {
    if (session !== current) throw new SessionEnded();
    if (e.status === 401) {
      endSession("Your session has expired or the token was rejected. Sign in again to continue.");
      throw new SessionEnded();
    }
    throw e;
  }
}

function report(e) {
  if (!(e instanceof SessionEnded)) setStatus(e.message, true);
}

// --- Session ---------------------------------------------------------------

function showLogin(message = "") {
  $("app").hidden = true;
  $("login").hidden = false;
  $("login-hint").hidden = !location.hash.startsWith("#scene=");
  $("login-error").textContent = message;
}

function clearScene() {
  composeCount++;
  closeInspector();
  if (session) {
    session.globe?.dataSources.removeAll();
    session.shown = null;
  }
  $("share").disabled = true;
  $("contents").hidden = true;
  $("clock").hidden = true;
  for (const id of ["summary", "legend", "entities"]) $(id).replaceChildren();
}

function endSession(message) {
  if (!session) return;
  clearScene();
  const { abort, expiry, globe } = session;
  session = null;
  clearTimeout(expiry);
  abort.abort();
  globe?.destroy();
  $("globe").replaceChildren();
  $("sat").replaceChildren();
  $("sat-b").replaceChildren();
  $("filter").value = "";
  setStatus("");
  showLogin(message);
}

/** Explicit sign-out also forgets the form, including the observer location, and the link. */
function signOut() {
  endSession("");
  $("scene-form").reset();
  updateFields();
  history.replaceState(null, "", location.pathname);
  $("login-hint").hidden = true;
}

async function startSession(token, expiresInSeconds) {
  session = { token, abort: new AbortController(), satellites: new Map(), cursor: null, total: 0, shown: null };
  if (expiresInSeconds > 0) {
    session.expiry = setTimeout(
      () => endSession("Your session has expired. Sign in again to continue."),
      Math.min(expiresInSeconds * 1000, 2 ** 31 - 1),
    );
  }
  const current = session;
  try {
    setStatus("Loading the satellite catalogue…");
    await loadPage(); // before the globe, so a bad token never gets that far
    $("login").hidden = true;
    $("app").hidden = false;
    current.globe = createGlobe();
  } catch (e) {
    if (session === current) endSession(e.message);
    return;
  }
  if (session.satellites.size === 0) {
    setStatus("The satellite catalogue is empty. Add satellites through the API, then sign in again.", true);
    return;
  }
  setStatus("Choose a satellite and compose a scene.");
  await openLink();
}

// --- Catalogue -------------------------------------------------------------

async function loadPage() {
  const cursor = session.cursor ? `&cursor=${encodeURIComponent(session.cursor)}` : "";
  const page = await api(`/v1/satellites?limit=${PAGE_SIZE}${cursor}`);
  for (const s of page.data) session.satellites.set(s.id, s);
  session.cursor = page.pagination.hasMore ? page.pagination.nextCursor : null;
  session.total = page.pagination.totalCount;
  renderCatalogue();
}

function renderCatalogue() {
  const needle = $("filter").value.trim().toLowerCase();
  const all = [...session.satellites.values()]
    .map((s) => ({ id: s.id, text: `${s.name} (${s.tle.lineOne.slice(2, 7).trim()})` }))
    .sort((x, y) => x.text.localeCompare(y.text));
  for (const select of [$("sat"), $("sat-b")]) {
    const chosen = select.value;
    // The current choice stays listed, so filtering never changes it silently.
    select.replaceChildren(...all
      .filter((s) => s.id === chosen || s.text.toLowerCase().includes(needle))
      .map((s) => new Option(s.text, s.id)));
    if (chosen) select.value = chosen;
  }
  if ($("sat-b").value === $("sat").value && $("sat-b").options.length > 1) {
    $("sat-b").selectedIndex = $("sat").selectedIndex === 0 ? 1 : 0;
  }
  $("compose").disabled = session.satellites.size === 0;
  $("load-all").hidden = !session.cursor;
  $("load-all").textContent = `Load all ${session.total} (${session.satellites.size} loaded)`;
}

async function loadAll() {
  $("load-all").disabled = true;
  try {
    while (session?.cursor) {
      await loadPage();
      setStatus(`Loaded ${session.satellites.size} of ${session.total} satellites.`);
    }
  } catch (e) {
    report(e); // the cursor is kept, so the button resumes where this stopped
  } finally {
    $("load-all").disabled = false;
  }
}

/** Makes sure a linked satellite is selectable even if its catalogue page is not loaded. */
async function ensureSatellite(id) {
  if (session.satellites.has(id)) return;
  let satellite;
  try {
    satellite = await api(`/v1/satellites/${id}`);
  } catch (e) {
    if (e.status === 404) throw new Error(`The link refers to a satellite that is not in this catalogue (${id}).`);
    throw e;
  }
  session.satellites.set(satellite.id, satellite);
}

// --- Scene form ------------------------------------------------------------

function updateFields() {
  const layer = $("layer").value;
  const pair = needsPair(layer);
  if (pair) $("compare").checked = true;
  $("compare").disabled = pair;
  $("sat-b-field").hidden = !$("compare").checked;
  $("observer-fields").hidden = layer !== "passes";
  $("max-km-field").hidden = layer !== "conjunction";
  $("minutes").step = layer === "conjunction" ? 60 : 1;
  if (layer === "conjunction") $("minutes").value = Math.min(1440, Math.ceil((Number($("minutes").value) || 60) / 60) * 60);
}

function readScene() {
  const start = $("start");
  if (start.validity.badInput) throw new Error("Start is not a complete date and time.");
  return validateScene({
    sat: $("sat").value,
    layer: $("layer").value,
    minutes: $("minutes").value,
    ...($("compare").checked ? { satB: $("sat-b").value } : {}),
    ...($("layer").value === "conjunction" ? { maxKm: $("max-km").value } : {}),
    // The control omits seconds when they are zero.
    ...(start.value ? { start: `${start.value.length === 16 ? `${start.value}:00` : start.value}Z` } : {}),
  });
}

function fillForm(scene) {
  $("filter").value = "";
  renderCatalogue();
  $("sat").value = scene.sat;
  $("layer").value = scene.layer;
  $("minutes").value = scene.minutes;
  $("compare").checked = Boolean(scene.satB);
  if (scene.satB) $("sat-b").value = scene.satB;
  if (scene.maxKm) $("max-km").value = scene.maxKm;
  $("start").value = scene.start ? scene.start.slice(0, 19) : "";
  updateFields();
}

/** Opens the scene in the URL, if there is one. */
async function openLink() {
  try {
    const scene = decodeSceneHash(location.hash);
    if (!scene) return;
    await ensureSatellite(scene.sat);
    if (scene.satB) await ensureSatellite(scene.satB);
    fillForm(scene);
    if (scene.layer === "passes" && !($("obs-lat").value && $("obs-lon").value)) {
      clearScene();
      setStatus("Links never carry the observer location. Enter it, then compose the scene.");
      $("obs-lat").focus();
      return;
    }
    await compose(scene);
  } catch (e) {
    if (e instanceof SessionEnded) return;
    clearScene();
    setStatus(`Cannot open the link. ${e.message}`, true);
  }
}

async function compose(linked) {
  const run = ++composeCount;
  $("compose").disabled = true;
  try {
    const scene = linked ?? readScene();
    const observer = scene.layer === "passes" ? validateObserver({
      lat: $("obs-lat").value, lon: $("obs-lon").value,
      altM: $("obs-alt").value, minElevation: $("obs-el").value,
    }) : null;
    const names = new Map([...session.satellites].map(([id, s]) => [id, s.name]));

    setStatus("Composing scene…");
    const result = await api("/v1/scenes", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(buildSceneRequest(scene, names, observer)),
    });
    const source = await Cesium.CzmlDataSource.load(result.czml);
    if (run !== composeCount || !session) return;

    clearScene();
    const mine = composeCount;
    style(source, scene, observer);
    await session.globe.dataSources.add(source);
    if (mine !== composeCount || !session) return;

    // The link pins the start the server used, so it reopens this scene and not a later one.
    session.shown = { scene: { ...scene, start: new Date(result.start).toISOString() }, source, czml: result.czml };
    history.replaceState(null, "", encodeSceneHash(session.shown.scene));
    renderContents(result, scene, observer);
    const approach = closestApproach(result.czml);
    if (approach) session.globe.clock.currentTime = Cesium.JulianDate.fromIso8601(approach.time);
    resetView();
    $("share").disabled = false;
    $("contents").hidden = false;
    $("clock").hidden = false;
    $("speed").value = "60"; // the multiplier the API puts in the document clock
    session.globe.clock.multiplier = 60;
    setPlaying(false);
    setStatus("Scene ready.");
  } catch (e) {
    report(e);
  } finally {
    if (session) $("compose").disabled = false;
  }
}

async function share() {
  const url = new URL(location.pathname, location.origin);
  url.hash = encodeSceneHash(session.shown.scene);
  const note = session.shown.scene.layer === "passes" ? " It does not include the observer location." : "";
  try {
    await navigator.clipboard.writeText(url.href);
    setStatus(`Link copied.${note}`);
  } catch {
    // No clipboard permission, or not a secure context.
    setStatus(`Copying is blocked here. Copy the link from the address bar.${note}`);
  }
}

// --- Globe -----------------------------------------------------------------

function createGlobe() {
  // CesiumWidget, not Viewer: Viewer's toolbar needs `unsafe-eval`.
  // Bundled NaturalEarthII imagery: no Ion token, no external origin.
  const imagery = Cesium.ImageryLayer.fromProviderAsync(
    Cesium.TileMapServiceImageryProvider.fromUrl(Cesium.buildModuleUrl("Assets/Textures/NaturalEarthII")));
  imagery.errorEvent.addEventListener(() => setStatus("The base map could not be loaded.", true));
  let globe;
  try {
    globe = new Cesium.CesiumWidget("globe", {
      baseLayer: imagery,
      showRenderLoopErrors: false,
      useBrowserRecommendedResolution: false, // draw at the display's real resolution
    });
  } catch {
    throw new Error("The globe could not start. This browser or device may not support WebGL 2.");
  }
  globe.scene.renderError.addEventListener(() =>
    setStatus("The globe stopped drawing after a graphics error. Reload the page.", true));
  globe.screenSpaceEventHandler.setInputAction(({ position }) => {
    const entity = globe.scene.pick(position)?.id;
    if (entity instanceof Cesium.Entity && parseEntityId(entity.id).satellites.length) select(entity);
  }, Cesium.ScreenSpaceEventType.LEFT_CLICK);
  globe.clock.onTick.addEventListener(renderClock);
  return globe;
}

/** Text on a dark plate, readable over both land and space. */
function label(text, fillColor, offsetY) {
  return new Cesium.LabelGraphics({
    text,
    fillColor,
    font: "13px sans-serif",
    showBackground: true,
    backgroundColor: Cesium.Color.BLACK.withAlpha(0.65),
    backgroundPadding: new Cesium.Cartesian2(6, 4),
    pixelOffset: new Cesium.Cartesian2(0, offsetY),
  });
}

/** Colours tracks by satellite and marks current positions. Every position comes from the API. */
function style(source, scene, observer) {
  const wholeScene = new Cesium.TimeIntervalCollection([
    new Cesium.TimeInterval({ start: source.clock.startTime, stop: source.clock.stopTime }),
  ]);
  for (const entity of source.entities.values) {
    if (entity.label) entity.label = label(entity.label.text, entity.label.fillColor, -22); // clear of satellite names
    if (!entity.path) continue;
    const { satellites: [id], kind } = parseEntityId(entity.id);
    if (!id) continue;
    const isPass = kind.startsWith("pass-");
    const color = Cesium.Color.fromBytes(...(id === scene.satB ? COLOR_B : COLOR_A));
    // Pass and illumination segments: draw all of them all the time, not only the current one.
    // Positions stay undefined outside a segment's own samples, so its marker still hides.
    if (isPass || kind.startsWith("illum-")) entity.availability = wholeScene;
    if (!kind.startsWith("illum-")) entity.path.material = new Cesium.ColorMaterialProperty(color);
    if (isPass) entity.path.width = 6;
    entity.point = new Cesium.PointGraphics({ pixelSize: isPass ? 12 : 9, color, outlineColor: Cesium.Color.BLACK, outlineWidth: 1 });
    if (isPass || kind === "rel-track") continue; // already labelled by another entity at the same place
    entity.label = label(session.satellites.get(id)?.name ?? id, color, 22);
  }
  if (observer) {
    source.entities.add({
      id: "observer",
      name: "Observer",
      position: Cesium.Cartesian3.fromDegrees(observer.lon, observer.lat, observer.altM),
      point: { pixelSize: 9, color: Cesium.Color.WHITE, outlineColor: Cesium.Color.BLACK, outlineWidth: 2 },
      label: label("Observer", Cesium.Color.WHITE, 22),
    });
  }
}

/** Frames the whole Earth and every orbit in the scene, facing the closest approach or satellite A's first position. */
function resetView() {
  const { globe, shown } = session;
  if (!shown) return;
  const radius = Math.max(sceneRadius(shown.czml), 6_800_000);
  const first = closestApproach(shown.czml)?.position
    ?? shown.czml.find((p) => p.position?.cartesian?.length > 3)?.position.cartesian.slice(1, 4);
  const { clientWidth: w, clientHeight: h } = globe.canvas;
  const distance = radius * 2.3 * Math.max(w / h, h / w);
  const direction = first ? new Cesium.Cartesian3(...first) : new Cesium.Cartesian3(1, 0, 0);
  Cesium.Cartesian3.normalize(direction, direction);
  globe.camera.setView({ destination: Cesium.Cartesian3.multiplyByScalar(direction, distance, direction) });
}

// --- Clock -----------------------------------------------------------------

function setPlaying(playing) {
  session.globe.clock.shouldAnimate = playing;
  $("play").textContent = playing ? "Pause" : "Play";
}

function renderClock(clock) {
  if (!session?.shown) return;
  const total = Cesium.JulianDate.secondsDifference(clock.stopTime, clock.startTime);
  const now = Cesium.JulianDate.secondsDifference(clock.currentTime, clock.startTime);
  $("scrub").value = total > 0 ? Math.round((now / total) * 1000) : 0;
  const text = utc(Cesium.JulianDate.toDate(clock.currentTime));
  if ($("time").textContent !== text) $("time").textContent = text;
}

function scrub() {
  const { clock } = session.globe;
  const total = Cesium.JulianDate.secondsDifference(clock.stopTime, clock.startTime);
  clock.currentTime = Cesium.JulianDate.addSeconds(
    clock.startTime, (Number($("scrub").value) / 1000) * total, new Cesium.JulianDate());
}

// --- Scene contents --------------------------------------------------------

function renderContents(result, scene, observer) {
  const summary = $("summary");
  summary.replaceChildren(el("p", `${utc(result.start)} to ${utc(result.end)}`));
  for (const id of [scene.sat, scene.satB].filter(Boolean)) {
    const { name, tle } = session.satellites.get(id);
    const epoch = tleEpoch(tle.lineOne);
    const days = epoch && (Date.parse(result.start) - epoch) / 86_400_000;
    summary.append(el("p", epoch
      ? `${name}: TLE epoch ${utc(epoch)}, ${Math.abs(days).toFixed(1)} days ${days >= 0 ? "before" : "after"} the scene starts. Accuracy falls with distance from the epoch.`
      : `${name}: TLE epoch could not be read.`));
  }
  if (result.droppedSamples) {
    summary.append(el("p", `${result.droppedSamples} positions could not be calculated and are missing from the tracks.`, "warn"));
  }

  if (scene.layer === "relativeMotion") {
    summary.append(el("p", "The range line and RTN values are for the scene start; they do not follow the clock."));
  }

  const items = [];
  let passes = 0;
  for (const packet of result.czml) {
    if (packet.id === "document") continue;
    const { kind } = parseEntityId(packet.id);
    if (kind.startsWith("pass-")) passes++;
    if (!packet.position && !packet.polyline) {
      // A packet with nothing to draw is the server's way of reporting a result.
      summary.append(el("p", kind === "safe"
        ? `No approach within ${scene.maxKm} km was found in this window. This is a screening result from public elements, not a clearance.`
        : packet.name, "warn"));
      continue;
    }
    const button = el("button", packet.name);
    button.type = "button";
    button.dataset.entity = packet.id;
    const [from, to] = (packet.availability ?? "").split("/");
    if (from && to) button.append(el("small", `${utc(from)} to ${utc(to)}`));
    // The on-globe label can sit behind a panel, so repeat its text here.
    if (packet.label?.text) button.append(el("small", packet.label.text));
    button.addEventListener("click", () => select(session.shown.source.entities.getById(packet.id)));
    const item = el("li");
    item.append(button);
    items.push(item);
  }
  if (observer && passes === 0) {
    summary.append(el("p", `No passes above ${observer.minElevation}° in this window.`, "warn"));
  }
  $("entities").replaceChildren(...items);

  const legend = scene.layer === "illumination"
    ? [["sun", "Sunlight"], ["penumbra", "Penumbra"], ["umbra", "Umbra"]]
    : [];
  if (scene.satB) legend.push(["a", "A (marker and track)"], ["b", "B (marker and track)"]);
  $("legend").replaceChildren(...legend.map(([swatch, text]) => {
    const item = el("li");
    item.append(el("span", undefined, `swatch ${swatch}`), text);
    return item;
  }));
}

// --- Inspector -------------------------------------------------------------

function closeInspector() {
  inspectCount++;
  $("inspector").hidden = true;
  $("inspector-title").textContent = "";
  $("inspector-body").replaceChildren();
  for (const b of $("entities").querySelectorAll("[aria-current]")) b.removeAttribute("aria-current");
}

/** Flies to an approach at a range that shows the miss distance to scale, with the clock at that moment. */
function showApproach({ position, time, missKm }) {
  session.globe.clock.currentTime = Cesium.JulianDate.fromIso8601(time);
  const radius = Math.max(missKm, 0.05) * 1000;
  session.globe.camera.flyToBoundingSphere(new Cesium.BoundingSphere(new Cesium.Cartesian3(...position), radius), {
    duration: 1.5,
    offset: new Cesium.HeadingPitchRange(0, -Math.PI / 4, radius * 6),
  });
}

/** Shows an entity, moving the clock to it if it does not exist at the current scene time. */
async function select(entity) {
  closeInspector();
  const run = inspectCount;
  const { clock } = session.globe;
  const interval = session.shown.czml.find((packet) => packet.id === entity.id)?.availability;
  if (interval) {
    const { start, stop } = Cesium.TimeInterval.fromIso8601({ iso8601: interval });
    const now = clock.currentTime;
    if (Cesium.JulianDate.lessThan(now, start) || Cesium.JulianDate.greaterThan(now, stop)) clock.currentTime = start;
  }
  const approach = closestApproach(session.shown.czml.filter((packet) => packet.id === entity.id));
  if (approach) {
    setPlaying(false);
    showApproach(approach);
  }
  const epoch = Cesium.JulianDate.toDate(clock.currentTime).toISOString();
  const { satellites } = parseEntityId(entity.id);

  $("entities").querySelector(`[data-entity="${CSS.escape(entity.id)}"]`)?.setAttribute("aria-current", "true");
  $("inspector-title").textContent = entity.name ?? "Entity";
  $("inspector").hidden = false;
  const body = $("inspector-body");
  body.replaceChildren(el("p", `State at ${utc(epoch)}`));

  await Promise.all(satellites.map(async (id) => {
    const block = el("section");
    block.append(el("h3", session.satellites.get(id)?.name ?? id), el("p", "Loading…"));
    body.append(block);
    let detail;
    try {
      const s = await api(`/v1/satellites/${id}/state?epoch=${encodeURIComponent(epoch)}`);
      detail = el("dl");
      for (const [term, value] of [
        ["Altitude", fixed(s.altitudeKm, 1, " km")],
        ["Speed (inertial)", fixed(Math.hypot(...(s.velocityEciKms ?? [NaN])), 3, " km/s")],
        ["Latitude", fixed(s.latitudeDeg, 3, "°")],
        ["Longitude", fixed(s.longitudeDeg, 3, "°")],
        ["Period", fixed(s.keplerianElements?.orbitalPeriodMinutes, 1, " min")],
        ["Inclination", fixed(s.keplerianElements?.inclinationDeg, 2, "°")],
        ["ID", id],
      ]) detail.append(el("dt", term), el("dd", value));
    } catch (e) {
      if (e instanceof SessionEnded) return;
      detail = el("p", `State unavailable. ${e.message}`, "warn");
    }
    if (run === inspectCount) block.lastChild.replaceWith(detail);
  }));
}

// --- Wiring ----------------------------------------------------------------

async function signIn(form, getToken) {
  const button = form.querySelector("button");
  button.disabled = true;
  $("login-error").textContent = "";
  try {
    const { token, expiresIn } = await getToken(new FormData(form));
    await startSession(token, expiresIn);
  } catch (e) {
    $("login-error").textContent = e.message;
  } finally {
    button.disabled = false;
    for (const secret of form.querySelectorAll("[type=password]")) secret.value = "";
  }
}

function init() {
  $("login-form").addEventListener("submit", (ev) => {
    ev.preventDefault();
    signIn(ev.target, async (f) => {
      try {
        return await request("/v1/auth/login", {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ email: f.get("email").trim(), password: f.get("password") }),
        });
      } catch (e) {
        throw e.status === 401 ? new Error("The email or password is wrong.") : e;
      }
    });
  });
  $("token-form").addEventListener("submit", (ev) => {
    ev.preventDefault();
    signIn(ev.target, async (f) => {
      const token = f.get("token").trim().replace(/^Bearer\s+/i, "");
      if (!/^[\w-]+\.[\w-]+\.[\w-]+$/.test(token)) throw new Error("That is not a JWT bearer token.");
      return { token };
    });
  });

  $("scene-form").addEventListener("submit", (ev) => { ev.preventDefault(); compose(); });
  $("filter").addEventListener("input", renderCatalogue);
  // Enter in the filter box should not compose a scene.
  $("filter").addEventListener("keydown", (ev) => { if (ev.key === "Enter") ev.preventDefault(); });
  $("load-all").addEventListener("click", loadAll);
  $("compare").addEventListener("change", updateFields);
  $("layer").addEventListener("change", updateFields);
  $("share").addEventListener("click", share);
  $("logout").addEventListener("click", signOut);
  $("inspector-close").addEventListener("click", closeInspector);
  $("play").addEventListener("click", () => setPlaying(!session.globe.clock.shouldAnimate));
  $("speed").addEventListener("change", (ev) => { session.globe.clock.multiplier = Number(ev.target.value); });
  $("scrub").addEventListener("input", scrub);
  $("reset-view").addEventListener("click", resetView);
  // Fires when the user opens another link in this tab; our own replaceState calls do not trigger it.
  window.addEventListener("hashchange", () => { if (session?.globe) openLink(); else if (!session) showLogin(); });

  updateFields();
  showLogin();
}

if (typeof Cesium === "undefined") $("no-cesium").hidden = false;
else {
  // Without this global Cesium loads its workers from /viewer/cesium/Workers instead of blob: URLs,
  // which the CSP blocks.
  delete globalThis.CESIUM_WORKERS;
  init();
}
