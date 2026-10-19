/**
 * What Kith tells an app's pages about the connection to the app's server.
 *
 * A page loaded in a Kith window, at `http://<endpoint id>.alt`, reaches its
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

/** One app server's connection, as the page's own origin sees it. */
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

/** Kith's API for an app's pages. */
interface Kith {
  /**
   * The page's own server: the host it was loaded from. Available from
   * document_start, with the values as they are, so a page can read it
   * before it opens any streams. Should the state change while the page
   * loads, the page may start with the value before; `change` follows
   * within moments.
   */
  readonly connection: KithConnection;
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
