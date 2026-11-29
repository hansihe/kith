/**
 * What Kith tells an app's pages about the connection to the app's server.
 *
 * A page loaded in a Kith window, at `https://<endpoint id>.alt`, reaches its
 * server over one iroh connection from the phone. `window.kith.connection`
 * says how that connection is doing, so the app can tell "the server is
 * down" from "my request failed", and knows when to reconnect its streams.
 *
 * Feature-detect it: `window.kith` is undefined everywhere else (other
 * browsers, pages outside `.alt`, frames of other sites).
 *
 * ```js
 * const connection = window.kith?.connection;
 * let generation = connection?.generation;
 * connection?.addEventListener("change", () => {
 *   const { state } = connection;
 *   if (state === "unreachable" || state === "not-paired") showBanner(state);
 *   else hideBanner(); // connected, idle, or connecting (wait)
 *   if (state === "connected" && connection.generation !== generation) {
 *     generation = connection.generation;
 *     reopenStreams(); // the old connection's streams have failed
 *   }
 * });
 * ```
 */

/** One server's connection (the app's own, or a backend's). */
interface KithConnection extends EventTarget {
  /**
   * - `"connected"`: there is a connection; requests go through. See
   *   {@link KithConnection.generation} and the stalls described there.
   * - `"idle"`: no connection is open because nothing has used it for a
   *   while (five minutes without a request or stream). Not an error:
   *   requests work as usual, and the next one dials (the state goes
   *   `"connecting"`, then `"connected"` with a new generation). Treat it
   *   like `"connected"` when deciding whether to make requests. Nothing
   *   needs reopening: a connection only goes idle once none of its
   *   streams has been open for that long.
   * - `"connecting"`: no verdict yet. The phone is dialling the server, for
   *   the first time, again after losing the connection, or because a
   *   request came while idle. Wait.
   * - `"unreachable"`: the last attempt failed: the server is off, or the
   *   phone has no network. The phone keeps dialling in the background, at
   *   once when its network changes; requests fail at once meanwhile. Wait;
   *   there is no need to retry from the page.
   * - `"not-paired"`: the server answered and refuses this phone (it was
   *   never paired, or was removed). Retrying won't help until the user
   *   pairs the phone again with a new invite: stop retrying, and say so.
   *
   * Changes fire `change`.
   */
  readonly state: "connected" | "idle" | "connecting" | "unreachable" | "not-paired";

  /**
   * How the connection reaches the server while `state` is `"connected"`:
   * `"direct"` (to one of the server's addresses, hole-punched if need be)
   * or `"relay"` (through an iroh relay: works everywhere, slower). Null in
   * every other state. Changes fire `change`; the connection and its
   * streams survive a path change.
   */
  readonly path: "direct" | "relay" | null;

  /**
   * The connection's round-trip time in milliseconds as of the last
   * change of `state`, `path` or `generation`; null unless connected. It
   * isn't kept current, and its changes fire nothing.
   */
  readonly rttMs: number | null;

  /**
   * Which connection to the server this is: one more for each new
   * connection the phone makes to it (0 before the first). It stays the
   * same while a connection moves between direct and relay paths. Changes
   * fire `change`, also when `state` is `"connected"` before and after (a
   * connection replaced quickly).
   *
   * Streams: when `state` leaves `"connected"`, or `generation` changes,
   * the connection before has already been closed, and every stream on it
   * (a fetch still loading, a WebSocket, an EventSource) has already
   * failed by the time `change` fires. An app can rely on its streams'
   * errors, and use `change` (state `"connected"`, new generation) to know
   * when to open them again.
   *
   * Before the phone notices that a connection died (the server crashed,
   * or the network path went away), its streams can stall for up to 8
   * seconds while `state` still says `"connected"`; a new stream opened
   * meanwhile gives it away within 3 seconds.
   *
   * Apps served in open mode (dumbpipe, a connection per stream) always
   * have generation 0.
   */
  readonly generation: number;

  addEventListener(
    type: "change",
    listener: (this: KithConnection, ev: Event) => any,
    options?: boolean | AddEventListenerOptions,
  ): void;
  addEventListener(
    type: string,
    listener: EventListenerOrEventListenerObject,
    options?: boolean | AddEventListenerOptions,
  ): void;
  removeEventListener(
    type: "change",
    listener: (this: KithConnection, ev: Event) => any,
    options?: boolean | EventListenerOptions,
  ): void;
  removeEventListener(
    type: string,
    listener: EventListenerOrEventListenerObject,
    options?: boolean | EventListenerOptions,
  ): void;
}

/**
 * A backend: another iroh server that the user added to this app, which
 * the app's pages reach at {@link KithBackend.url}. Each app has its own
 * backends; the same server added to two apps is two backends, with a
 * separate identity of the phone for each.
 *
 * The backend is another origin of the same site (`https://<backend
 * id>.<app id>.alt`), so requests to it are cross-origin: the backend
 * must answer with `Access-Control-Allow-Origin: https://<app id>.alt` (and
 * `Access-Control-Allow-Credentials: true` for cookies), and answer
 * preflights. Kith doesn't add these headers, nor does kith-server; see
 * its `examples/backend.rs`. It can't be loaded as a page or in a frame.
 */
interface KithBackend {
  /** The backend's endpoint id, in z-base-32. */
  readonly id: string;
  /** `https://<backend id>.<app id>.alt`, without a trailing slash. */
  readonly url: string;
  /** What the user called it, or null. */
  readonly name: string | null;
  /** The phone's connection to it, as for the app's own server. */
  readonly connection: KithConnection;
}

/**
 * A signed app's versions (its manifest's `version`): the one this page
 * was loaded from, and a newer one the phone has downloaded. A new version
 * is served from the next page load (Kith's window offers a reload too);
 * `updateready` fires on {@link Kith} when one is waiting.
 *
 * ```js
 * window.kith?.addEventListener("updateready", () => {
 *   showBanner(`Version ${kith.update.ready} is ready`, () => location.reload());
 * });
 * ```
 */
interface KithUpdate {
  /**
   * The version served now. A page loaded before an update applied keeps
   * running the older one's code, while this says the newer: compare it
   * with a version built into the page to tell.
   */
  readonly version: number;
  /** A newer version that applies at the next page load, or null. */
  readonly ready: number | null;
}

/** Kith's API for an app's pages. */
interface Kith extends EventTarget {
  /**
   * The page's own server: the host it was loaded from. Available from
   * document_start, with the values as they are, so a page can read it
   * before it opens any streams. Should the state change while the page
   * loads, the page may start with the value before; `change` follows
   * within moments.
   *
   * Undefined for a signed app, whose files the phone keeps and serves
   * itself: it has no server of its own (its backends have connections).
   */
  readonly connection?: KithConnection;

  /**
   * The app's backends, in the order they were added. A frozen array,
   * replaced (and `backendschange` fired on `kith`) when one is added,
   * removed or renamed; a backend keeps its object while it is on the
   * list. Available from document_start, like `connection`.
   */
  readonly backends: readonly KithBackend[];

  /**
   * Asks the user to add the server behind `link` (a `kith://add` link,
   * with or without an invite) as a backend of this app. Kith shows its
   * own sheet; nothing happens unless the user agrees there, and the page
   * learns nothing about the server until then.
   *
   * Resolves with the new backend (already on {@link Kith.backends}), or
   * with an existing one if the server is a backend of this app already,
   * or null if the user said no. Rejects if the link isn't one, if
   * adding failed (the server couldn't be reached, or refused the
   * invite), or while another request of this app is waiting for the
   * user.
   */
  addBackend(link: string): Promise<KithBackend | null>;

  /**
   * A signed app's versions; undefined for an app served by its own
   * server.
   */
  readonly update?: KithUpdate;

  addEventListener(
    type: "backendschange" | "updateready",
    listener: (this: Kith, ev: Event) => any,
    options?: boolean | AddEventListenerOptions,
  ): void;
  addEventListener(
    type: string,
    listener: EventListenerOrEventListenerObject,
    options?: boolean | AddEventListenerOptions,
  ): void;
  removeEventListener(
    type: "backendschange" | "updateready",
    listener: (this: Kith, ev: Event) => any,
    options?: boolean | EventListenerOptions,
  ): void;
  removeEventListener(
    type: string,
    listener: EventListenerOrEventListenerObject,
    options?: boolean | EventListenerOptions,
  ): void;
}

interface Window {
  /**
   * Present in Kith's windows, on an app's own pages and frames of the
   * same app; undefined everywhere else.
   *
   * Kith also fires the standard `offline` event on `window` when `state`
   * becomes `"unreachable"` or `"not-paired"`, and `online` when it is
   * `"connected"` again after that. `"idle"` fires neither (connected to
   * idle and back is not a disconnection), nor do path and generation
   * changes alone. They are untrusted events (`isTrusted` is false), and the
   * browser fires its own as well when the phone's network goes and comes
   * back. `navigator.onLine` is the browser's: it reflects the phone's
   * network, not the server.
   */
  readonly kith?: Kith;
}
