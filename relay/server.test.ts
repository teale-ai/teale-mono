import { beforeAll, describe, expect, mock, spyOn, test } from "bun:test";
import { mkdtempSync } from "node:fs";
import { createServer } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";

// server.ts starts listening when it is imported, on PORT, and writes its
// event log to RELAY_LOG_DIR; both are read at module load.
let url = "";
let LIMITS: typeof import("./server.ts").LIMITS;
let socketMessageLimit: number | undefined;
/** The relay's own message callback. */
let onMessage: (ws: unknown, message: string) => void;

function freePort(): Promise<number> {
  return new Promise((resolve, reject) => {
    const probe = createServer();
    probe.once("error", reject);
    probe.listen(0, "127.0.0.1", () => {
      const address = probe.address();
      const port = typeof address === "object" && address ? address.port : 0;
      probe.close(() => resolve(port));
    });
  });
}

beforeAll(async () => {
  process.env.RELAY_LOG_DIR = mkdtempSync(join(tmpdir(), "relay-server-"));
  process.env.PORT = String(await freePort());
  url = `ws://127.0.0.1:${process.env.PORT}/ws`;
  const serve = spyOn(Bun, "serve");
  ({ LIMITS } = await import("./server.ts"));
  const { websocket } = serve.mock.calls[0][0] as Message;
  socketMessageLimit = websocket.maxPayloadLength;
  onMessage = websocket.message;
  serve.mockRestore();
});

type Message = Record<string, any>;

const isBroadcast = (message: Message) => "peerJoined" in message || "peerLeft" in message;

class Client {
  private ws: WebSocket;
  private queue: Message[] = [];
  private waiting: ((message: Message) => void) | null = null;
  /** Settles when the connection ends. */
  readonly closed: Promise<void>;

  private constructor(ws: WebSocket) {
    this.ws = ws;
    this.closed = new Promise((resolve) => {
      ws.onclose = () => resolve();
    });
    ws.onmessage = (event) => {
      const message = JSON.parse(String(event.data));
      if (this.waiting) {
        const resolve = this.waiting;
        this.waiting = null;
        resolve(message);
      } else {
        this.queue.push(message);
      }
    };
  }

  static async connect(): Promise<Client> {
    for (let attempt = 0; ; attempt++) {
      const ws = new WebSocket(url);
      const opened = await new Promise<boolean>((resolve) => {
        ws.onopen = () => resolve(true);
        ws.onerror = () => resolve(false);
      });
      if (opened) return new Client(ws);
      if (attempt >= 50) throw new Error(`could not connect to ${url}`);
      await new Promise((resolve) => setTimeout(resolve, 100));
    }
  }

  send(message: Message) {
    this.sendRaw(JSON.stringify(message));
  }

  sendRaw(message: string | Uint8Array) {
    this.ws.send(message);
  }

  private next(timeoutMs: number): Promise<Message> {
    const queued = this.queue.shift();
    if (queued) return Promise.resolve(queued);
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        this.waiting = null;
        reject(new Error("no message within the timeout"));
      }, timeoutMs);
      this.waiting = (message) => {
        clearTimeout(timer);
        resolve(message);
      };
    });
  }

  /** Every message this socket receives, up to and including the first that `match` accepts. */
  async until(match: (message: Message) => boolean, timeoutMs = 5000): Promise<Message[]> {
    const seen: Message[] = [];
    for (;;) {
      const message = await this.next(timeoutMs);
      seen.push(message);
      if (match(message)) return seen;
    }
  }

  /** The next message that is not a peerJoined/peerLeft broadcast. */
  async reply(): Promise<Message> {
    const seen = await this.until((message) => !isBroadcast(message));
    return seen[seen.length - 1];
  }

  register(nodeID: string): Promise<Message> {
    this.send({
      register: { nodeID, publicKey: nodeID, displayName: "test", capabilities: {}, signature: "" },
    });
    return this.reply();
  }

  close() {
    this.ws.close();
  }
}

function hexID(): string {
  return Array.from(crypto.getRandomValues(new Uint8Array(32)), (b) => b.toString(16).padStart(2, "0")).join("");
}

// Printable, but not ASCII: a three-byte character among hex digits.
const WIDE_ID = "a".repeat(15) + "€" + "b".repeat(48);

const FORWARDED = ["offer", "answer", "iceCandidate", "relayOpen", "relayReady", "relayData", "relayClose"];

describe("node IDs", () => {
  test("a register with a non-ASCII nodeID is refused, not stored and not broadcast", async () => {
    const watcher = await Client.connect();
    expect((await watcher.register(hexID())).registerAck).toBeDefined();

    const refused = await Client.connect();
    const reply = await refused.register(WIDE_ID);
    expect(reply.error?.code).toBe("invalid_node_id");
    expect(reply.registerAck).toBeUndefined();

    // The refusal was sent before this registration is handled, so any
    // broadcast for the refused ID would reach the watcher before this one.
    const joined = await Client.connect();
    const joinedID = hexID();
    expect((await joined.register(joinedID)).registerAck.nodeID).toBe(joinedID);
    const heard = await watcher.until((m) => m.peerJoined?.nodeID === joinedID);
    expect(heard.map((m) => m.peerJoined?.nodeID)).not.toContain(WIDE_ID);

    watcher.send({ discover: { requestingNodeID: hexID() } });
    const listed = (await watcher.reply()).discoverResponse.peers.map((p: Message) => p.nodeID);
    expect(listed).toContain(joinedID);
    expect(listed).not.toContain(WIDE_ID);

    // The refused socket can register properly afterwards.
    expect((await refused.register(hexID())).registerAck).toBeDefined();
    for (const client of [watcher, refused, joined]) client.close();
  });

  test("only 1 to 128 printable ASCII characters other than space are accepted", async () => {
    for (const nodeID of ["a".repeat(129), "node one", "node\tone", "node\u007f", "node\n", "été", "\u{1f600}"]) {
      const client = await Client.connect();
      expect((await client.register(nodeID)).error?.code).toBe("invalid_node_id");
      client.close();
    }
    for (const nodeID of ["x", "a".repeat(128), "!~node-1_A.b:c"]) {
      const client = await Client.connect();
      expect((await client.register(nodeID)).registerAck?.nodeID).toBe(nodeID);
      client.close();
    }
  });

  test("a forwarded message with a non-ASCII fromNodeID or toNodeID is refused and not delivered", async () => {
    const sender = await Client.connect();
    const senderID = hexID();
    await sender.register(senderID);
    const target = await Client.connect();
    const targetID = hexID();
    await target.register(targetID);

    for (const kind of FORWARDED) {
      for (const ids of [
        { fromNodeID: WIDE_ID, toNodeID: targetID },
        { fromNodeID: senderID, toNodeID: WIDE_ID },
        { toNodeID: targetID },
      ]) {
        sender.send({ [kind]: { ...ids, sessionID: "s-1" } });
        expect((await sender.reply()).error?.code).toBe("invalid_node_id");
      }
    }
    // Swift's {"_0": ...} wrapper is checked the same way.
    sender.send({ relayOpen: { _0: { fromNodeID: WIDE_ID, toNodeID: targetID, sessionID: "s-1" } } });
    expect((await sender.reply()).error?.code).toBe("invalid_node_id");

    // Same socket, same order: everything the target receives before this
    // valid message would have been sent before it.
    const open = { fromNodeID: senderID, toNodeID: targetID, sessionID: "s-2" };
    sender.send({ relayOpen: open });
    const received = await target.until((m) => m.relayOpen?.sessionID === "s-2");
    expect(received.filter((m) => !isBroadcast(m))).toEqual([{ relayOpen: open }]);
    sender.close();
    target.close();
  });

  test("a discover with a non-ASCII or missing requestingNodeID is refused", async () => {
    const client = await Client.connect();
    await client.register(hexID());
    client.send({ discover: { requestingNodeID: WIDE_ID } });
    expect((await client.reply()).error?.code).toBe("invalid_node_id");
    client.send({ discover: {} });
    expect((await client.reply()).error?.code).toBe("invalid_node_id");
    client.close();
  });

  test("64-hex IDs register, are broadcast and forward as before", async () => {
    const a = await Client.connect();
    const aID = hexID();
    const ack = await a.register(aID);
    expect(ack.registerAck.nodeID).toBe(aID);
    expect(ack.registerAck.ttlSeconds).toBe(300);

    const b = await Client.connect();
    const bID = hexID();
    await b.register(bID);
    const heard = await a.until((m) => m.peerJoined?.nodeID === bID);
    expect(heard[heard.length - 1]).toEqual({ peerJoined: { nodeID: bID, displayName: "test" } });

    for (const kind of FORWARDED) {
      const payload = { fromNodeID: aID, toNodeID: bID, sessionID: `s-${kind}`, data: "eyJ4IjoxfQ==" };
      a.send({ [kind]: payload });
      expect(await b.reply()).toEqual({ [kind]: payload });
    }

    a.send({ discover: { requestingNodeID: aID } });
    const listed = (await a.reply()).discoverResponse.peers.map((p: Message) => p.nodeID);
    expect(listed).toContain(bID);
    expect(listed).not.toContain(aID);

    // A well-formed ID that is not connected still gets peer_not_found.
    const absent = hexID();
    a.send({ relayOpen: { fromNodeID: aID, toNodeID: absent, sessionID: "s-x" } });
    expect(await a.reply()).toEqual({
      error: { code: "peer_not_found", message: `Peer ${absent} is not connected` },
    });
    a.close();
    b.close();
  });
});

describe("messages that cannot be handled", () => {
  const register = (displayName: string) =>
    `{"register":{"nodeID":"unexpected","publicKey":"k","displayName":${displayName},"capabilities":{},"signature":""}}`;
  const notHandled = { code: "invalid_message", message: "Could not handle relay message" };
  const notText = { code: "invalid_register", message: "register: displayName must be text" };
  const unexpected: [string, string, Message][] = [
    ["the message as a whole", "null", notHandled],
    ["displayName, without a text form", register(`{"toString":1,"valueOf":1}`), notText],
    ["displayName, an object", register(`{"a":[]}`), notText],
    ["displayName, a number", register("7"), notText],
    ["displayName, null", register("null"), notText],
  ];

  for (const [what, message, error] of unexpected) {
    test(`${what}: answered with an error, and both sides go on`, async () => {
      const other = await Client.connect();
      const otherID = hexID();
      await other.register(otherID);
      const client = await Client.connect();
      client.sendRaw(message);
      expect(await client.reply()).toEqual({ error });
      expect((await client.register(hexID())).registerAck).toBeDefined();
      client.send({ discover: { requestingNodeID: hexID() } });
      const listed = (await client.reply()).discoverResponse.peers.map((p: Message) => p.nodeID);
      expect(listed).toContain(otherID);
      expect(listed).not.toContain("unexpected");
      other.close();
      client.close();
    });
  }

  test("the answer does not depend on the log", async () => {
    const client = await Client.connect();
    const log = spyOn(console, "log").mockImplementation(() => {
      throw new Error("no log");
    });
    try {
      // One log line stands for 100 messages, so one of these writes it.
      for (let i = 0; i < 100; i++) client.sendRaw("null");
      for (let i = 0; i < 100; i++) expect(await client.reply()).toEqual({ error: notHandled });
    } finally {
      log.mockRestore();
    }
    expect((await client.register(hexID())).registerAck).toBeDefined();
    client.close();
  });

  test("the log line is one fixed text", async () => {
    const client = await Client.connect();
    const lines: string[] = [];
    const log = spyOn(console, "log").mockImplementation((line: string) => void lines.push(line));
    try {
      for (let i = 0; i < 100; i++) client.sendRaw("null");
      for (let i = 0; i < 100; i++) await client.reply();
    } finally {
      log.mockRestore();
    }
    const written = lines.filter((line) => line.startsWith("[message]"));
    expect(written).toEqual(["[message] could not be handled (one line for every 100)"]);
    client.close();
  });

  test("an answer that cannot be sent has no consequence", () => {
    const send = mock(() => {
      throw new Error("no connection");
    });
    expect(() => onMessage({ send }, "null")).not.toThrow();
    expect(send).toHaveBeenCalledTimes(1);
  });

  test("a registration without a displayName is accepted as before", async () => {
    const client = await Client.connect();
    const id = hexID();
    client.send({ register: { nodeID: id, publicKey: id, capabilities: {}, signature: "" } });
    expect((await client.reply()).registerAck?.nodeID).toBe(id);
    client.close();
  });
});

const SESSION_ID_ERROR = "sessionID must be 1 to 128 printable ASCII characters";

const REFUSED_SESSION_IDS: [string, unknown][] = [
  ["is not ASCII", "s-relay€-1"],
  ["is empty", ""],
  ["is 129 characters long", "s".repeat(129)],
  ["holds a space", "s 1"],
  ["is a number", 7],
  ["is null", null],
  ["is an object", { id: "s-1" }],
];

describe("session IDs", () => {
  async function pair() {
    const sender = await Client.connect();
    const senderID = hexID();
    await sender.register(senderID);
    const target = await Client.connect();
    const targetID = hexID();
    await target.register(targetID);
    return { sender, senderID, target, targetID };
  }

  /** What the target receives before a valid message sent last on the sender's socket. */
  async function receivedBefore(sender: Client, senderID: string, target: Client, targetID: string) {
    const marker = { fromNodeID: senderID, toNodeID: targetID, sessionID: "s-marker" };
    sender.send({ relayOpen: marker });
    const received = await target.until((m) => m.relayOpen?.sessionID === "s-marker");
    return received.filter((m) => !isBroadcast(m)).slice(0, -1);
  }

  /** A discover answer comes next only if no error is waiting for the sender. */
  async function expectNoError(sender: Client, senderID: string) {
    sender.send({ discover: { requestingNodeID: senderID } });
    expect((await sender.reply()).discoverResponse).toBeDefined();
  }

  for (const [what, sessionID] of REFUSED_SESSION_IDS) {
    test(`a forwarded message whose sessionID ${what} is refused and not delivered`, async () => {
      const { sender, senderID, target, targetID } = await pair();
      for (const kind of FORWARDED) {
        sender.send({ [kind]: { fromNodeID: senderID, toNodeID: targetID, sessionID } });
        expect((await sender.reply()).error).toEqual({ code: "invalid_session_id", message: `${kind}: ${SESSION_ID_ERROR}` });
      }
      expect(await receivedBefore(sender, senderID, target, targetID)).toEqual([]);
      sender.close();
      target.close();
    });
  }

  test("Swift's {\"_0\": ...} wrapper is checked the same way", async () => {
    const { sender, senderID, target, targetID } = await pair();
    sender.send({ relayClose: { _0: { fromNodeID: senderID, toNodeID: targetID, sessionID: "s-relay€-1" } } });
    expect((await sender.reply()).error?.code).toBe("invalid_session_id");
    expect(await receivedBefore(sender, senderID, target, targetID)).toEqual([]);

    const close = { fromNodeID: senderID, toNodeID: targetID, sessionID: crypto.randomUUID().toUpperCase() };
    sender.send({ relayClose: { _0: close } });
    expect(await target.reply()).toEqual({ relayClose: close });
    sender.close();
    target.close();
  });

  test("a forwarded message without a sessionID is forwarded as before", async () => {
    const { sender, senderID, target, targetID } = await pair();
    for (const kind of FORWARDED) {
      const payload = { fromNodeID: senderID, toNodeID: targetID, data: "eyJ4IjoxfQ==" };
      sender.send({ [kind]: payload });
      expect(await target.reply()).toEqual({ [kind]: payload });
    }
    await expectNoError(sender, senderID);
    sender.close();
    target.close();
  });

  test("UUIDs, 32 hex characters and the 1 and 128 character bounds are forwarded unchanged", async () => {
    const { sender, senderID, target, targetID } = await pair();
    const uuid = crypto.randomUUID();
    for (const sessionID of [uuid, uuid.toUpperCase(), hexID().slice(0, 32), "x", "s".repeat(128), "!~s-1_A.b:c"]) {
      for (const kind of FORWARDED) {
        const payload = { fromNodeID: senderID, toNodeID: targetID, sessionID, data: "eyJ4IjoxfQ==" };
        sender.send({ [kind]: payload });
        expect(await target.reply()).toEqual({ [kind]: payload });
      }
    }
    await expectNoError(sender, senderID);
    sender.close();
    target.close();
  });
});

const jsonBytes = (value: unknown) => Buffer.byteLength(JSON.stringify(value));

/** Text whose JSON, quotes included, is `bytes` long. */
const text = (bytes: number) => "n".repeat(bytes - 2);

/** An object whose JSON is `bytes` long. */
const objectOf = (bytes: number) => ({ note: text(bytes - jsonBytes({ note: "" }) + 2) });

/** `levels` arrays inside each other. */
const nested = (levels: number): unknown[] => (levels === 1 ? [] : [nested(levels - 1)]);

const names = (count: number) => Array.from({ length: count }, (_, i) => `m${i}`);

function registration(nodeID: string, fields: Message = {}): Message {
  return { register: { nodeID, publicKey: nodeID, displayName: "test", capabilities: {}, signature: "", ...fields } };
}

/** The same registration, filled up to `bytes` in a field that has no limit of its own. */
function registrationOf(nodeID: string, bytes: number): Message {
  const signature = "0".repeat(bytes - jsonBytes(registration(nodeID)));
  return registration(nodeID, { signature });
}

/** The records discovery hands out, by node ID, as `asker` gets them. */
async function discovered(asker: Client): Promise<Map<string, Message>> {
  asker.send({ discover: { requestingNodeID: hexID() } });
  const peers = (await asker.reply()).discoverResponse.peers;
  return new Map(peers.map((peer: Message) => [peer.nodeID, peer]));
}

describe("registration size limits", () => {
  // Each limit: what is exactly at it, what is just over it, what the refusal names.
  const cases: [string, () => { at: (id: string) => Message; over: (id: string) => Message; says: string }][] = [
    ["the whole message", () => ({
      at: (id) => registrationOf(id, LIMITS.registrationBytes),
      over: (id) => registrationOf(id, LIMITS.registrationBytes + 1),
      says: `the message: over ${LIMITS.registrationBytes} bytes`,
    })],
    ["the display name", () => ({
      at: (id) => registration(id, { displayName: text(LIMITS.displayNameBytes) }),
      over: (id) => registration(id, { displayName: text(LIMITS.displayNameBytes + 1) }),
      says: `displayName: over ${LIMITS.displayNameBytes} bytes`,
    })],
    ["a display name of two-byte characters", () => ({
      at: (id) => registration(id, { displayName: "\u00e9".repeat((LIMITS.displayNameBytes - 2) / 2) }),
      over: (id) => registration(id, { displayName: "\u00e9".repeat(LIMITS.displayNameBytes / 2) }),
      says: `displayName: over ${LIMITS.displayNameBytes} bytes`,
    })],
    ["the public key", () => ({
      at: (id) => registration(id, { publicKey: text(LIMITS.publicKeyBytes) }),
      over: (id) => registration(id, { publicKey: text(LIMITS.publicKeyBytes + 1) }),
      says: `publicKey: over ${LIMITS.publicKeyBytes} bytes`,
    })],
    ["the WireGuard key", () => ({
      at: (id) => registration(id, { wgPublicKey: text(LIMITS.publicKeyBytes) }),
      over: (id) => registration(id, { wgPublicKey: text(LIMITS.publicKeyBytes + 1) }),
      says: `wgPublicKey: over ${LIMITS.publicKeyBytes} bytes`,
    })],
    ["the capabilities", () => ({
      at: (id) => registration(id, { capabilities: objectOf(LIMITS.capabilitiesBytes) }),
      over: (id) => registration(id, { capabilities: objectOf(LIMITS.capabilitiesBytes + 1) }),
      says: `capabilities: over ${LIMITS.capabilitiesBytes} bytes`,
    })],
    ["the depth of the capabilities", () => ({
      at: (id) => registration(id, { capabilities: { list: nested(LIMITS.depth - 1) } }),
      over: (id) => registration(id, { capabilities: { list: nested(LIMITS.depth) } }),
      says: `capabilities: more than ${LIMITS.depth} levels deep`,
    })],
    ["the number of models", () => ({
      at: (id) => registration(id, { capabilities: { loadedModels: names(6), swappableModels: names(LIMITS.models - 6) } }),
      over: (id) => registration(id, { capabilities: { loadedModels: names(6), swappableModels: names(LIMITS.models - 5) } }),
      says: `capabilities: more than ${LIMITS.models} models`,
    })],
    ["a loaded model's name", () => ({
      at: (id) => registration(id, { capabilities: { loadedModels: ["m", text(LIMITS.modelNameBytes)] } }),
      over: (id) => registration(id, { capabilities: { loadedModels: ["m", text(LIMITS.modelNameBytes + 1)] } }),
      says: `capabilities: a model name over ${LIMITS.modelNameBytes} bytes`,
    })],
    ["a swappable model's name", () => ({
      at: (id) => registration(id, { capabilities: { swappableModels: [text(LIMITS.modelNameBytes)] } }),
      over: (id) => registration(id, { capabilities: { swappableModels: [text(LIMITS.modelNameBytes + 1)] } }),
      says: `capabilities: a model name over ${LIMITS.modelNameBytes} bytes`,
    })],
  ];

  for (const [what, build] of cases) {
    test(`${what}: accepted at the limit, refused just over it`, async () => {
      const { at, over, says } = build();
      const watcher = await Client.connect();
      expect((await watcher.register(hexID())).registerAck).toBeDefined();
      const client = await Client.connect();

      const refusedID = hexID();
      client.send(over(refusedID));
      expect(await client.reply()).toEqual({ error: { code: "registration_too_large", message: `register: ${says}` } });

      // A normal registration and a normal discovery go on as ever, and
      // nothing of the refused one was told or kept.
      const normal = await Client.connect();
      const normalID = hexID();
      expect((await normal.register(normalID)).registerAck.nodeID).toBe(normalID);
      const heard = await watcher.until((m) => m.peerJoined?.nodeID === normalID);
      expect(heard.map((m) => m.peerJoined?.nodeID)).not.toContain(refusedID);
      let listed = await discovered(watcher);
      expect(listed.has(normalID)).toBe(true);
      expect(listed.has(refusedID)).toBe(false);

      // The same connection registers with a value at the limit, unchanged.
      const acceptedID = hexID();
      const accepted = at(acceptedID);
      client.send(accepted);
      expect((await client.reply()).registerAck?.nodeID).toBe(acceptedID);
      listed = await discovered(watcher);
      const { displayName, publicKey, capabilities } = accepted.register;
      expect(listed.get(acceptedID)).toMatchObject({ displayName, publicKey, capabilities });
      expect(listed.get(acceptedID)?.wgPublicKey).toEqual(accepted.register.wgPublicKey ?? null);
      for (const each of [watcher, client, normal]) each.close();
    });
  }

  test("a binary message and Swift's {\"_0\": ...} wrapper are measured the same way", async () => {
    const client = await Client.connect();
    const wrapped = (id: string, displayName: string) =>
      Buffer.from(JSON.stringify({ register: { _0: registration(id, { displayName }).register } }));
    client.sendRaw(wrapped(hexID(), text(LIMITS.displayNameBytes + 1)));
    expect((await client.reply()).error?.code).toBe("registration_too_large");
    client.sendRaw(Buffer.from(JSON.stringify(registrationOf(hexID(), LIMITS.registrationBytes + 1))));
    expect((await client.reply()).error?.code).toBe("registration_too_large");
    const id = hexID();
    client.sendRaw(wrapped(id, text(LIMITS.displayNameBytes)));
    expect((await client.reply()).registerAck?.nodeID).toBe(id);
    client.close();
  });

  test("a refused refresh leaves the earlier registration as it was", async () => {
    const watcher = await Client.connect();
    const client = await Client.connect();
    const id = hexID();
    const capabilities = { loadedModels: ["qwen/qwen3-8b"] };
    client.send(registration(id, { wgPublicKey: hexID(), capabilities }));
    expect((await client.reply()).registerAck).toBeDefined();
    const { lastSeen: _before, ...before } = (await discovered(watcher)).get(id)!;
    expect(before).toMatchObject({ publicKey: id, displayName: "test", capabilities });
    // Every field differs from the earlier one.
    const other = { publicKey: hexID(), wgPublicKey: hexID(), displayName: "other" };
    client.send(registration(id, { ...other, capabilities: objectOf(LIMITS.capabilitiesBytes + 1) }));
    expect((await client.reply()).error?.code).toBe("registration_too_large");
    // lastSeen alone may move: every message on the connection moves it.
    const { lastSeen: _after, ...after } = (await discovered(watcher)).get(id)!;
    expect(after).toEqual(before);
    watcher.close();
    client.close();
  });
});

describe("registration fields", () => {
  const depth = 2_000_000;
  const tooDeep = `{"inner":${"[".repeat(depth)}${"]".repeat(depth)}}`;
  // What JSON.stringify writes for half of a UTF-16 pair.
  const HALF = "\ud800";
  const json = JSON.stringify;
  const tooLarge = (message: string) => ({ code: "registration_too_large", message: `register: ${message}` });
  const invalid = (message: string) => ({ code: "invalid_register", message: `register: ${message}` });
  const listOfText = (name: string) => invalid(`capabilities: ${name} must be a list of text`);
  const unicode = invalid("text must be valid Unicode");

  // [what, field, its JSON, the answer]
  const refused: [string, string, string, Message][] = [
    ...["displayName", "publicKey", "wgPublicKey"].flatMap((field): [string, string, string, Message][] => [
      [`${field}, nested`, field, tooDeep, tooLarge("the message: over 32768 bytes")],
      [`${field}, an object`, field, json({ a: 1 }), invalid(`${field} must be text`)],
      [`${field}, a list`, field, json(["a"]), invalid(`${field} must be text`)],
      [`${field}, a number`, field, "7", invalid(`${field} must be text`)],
      [`${field}, not Unicode`, field, json(HALF), unicode],
    ]),
    ["publicKey, null", "publicKey", "null", invalid("publicKey must be text")],
    ["capabilities, nested", "capabilities", tooDeep, tooLarge("the message: over 32768 bytes")],
    ["capabilities, nested in a small message", "capabilities", json({ list: nested(200) }), tooLarge("capabilities: more than 16 levels deep")],
    ["capabilities, text", "capabilities", json("a"), invalid("capabilities must be an object")],
    ["capabilities, a list", "capabilities", "[]", invalid("capabilities must be an object")],
    ["capabilities, null", "capabilities", "null", invalid("capabilities must be an object")],
    ["capabilities, a key that is not Unicode", "capabilities", json({ [HALF]: 1 }), unicode],
    ...["loadedModels", "swappableModels"].flatMap((list): [string, string, string, Message][] => [
      [`${list}, text`, "capabilities", json({ [list]: "a" }), listOfText(list)],
      [`${list}, null`, "capabilities", json({ [list]: null }), listOfText(list)],
      [`${list}, with a number`, "capabilities", json({ [list]: ["a", 7] }), listOfText(list)],
      [`${list}, not Unicode`, "capabilities", json({ [list]: ["a", HALF] }), unicode],
    ]),
  ];

  for (const [what, field, value, error] of refused) {
    test(`${what}: refused, and another client's discovery still returns the list`, async () => {
      const other = await Client.connect();
      const otherID = hexID();
      await other.register(otherID);
      const client = await Client.connect();
      const id = hexID();
      const rest = json(registration(id, { [field]: undefined }).register).slice(1);
      client.sendRaw(`{"register":{"${field}":${value},${rest}}`);
      // Asked while the registration is on its way, and again after its answer.
      for (const answered of [false, true]) {
        if (answered) expect(await client.reply()).toEqual({ error });
        const listed = await discovered(other);
        expect(listed.has(otherID)).toBe(true);
        expect(listed.has(id)).toBe(false);
      }
      // The refused client can register properly afterwards, and is listed then.
      expect((await client.register(id)).registerAck?.nodeID).toBe(id);
      expect((await discovered(other)).has(id)).toBe(true);
      other.close();
      client.close();
    });
  }

  test("text in any script is handed out unchanged", async () => {
    const client = await Client.connect();
    const id = hexID();
    const fields = { displayName: "Estúdio 工作室 \u{1f600} \\ud800", capabilities: { loadedModels: ["模型/é"] } };
    client.send(registration(id, fields));
    expect((await client.reply()).registerAck?.nodeID).toBe(id);
    expect((await discovered(client)).get(id)).toMatchObject(fields);
    client.close();
  });

  test("a field left out stays out, and a wgPublicKey left out or null is null", async () => {
    const client = await Client.connect();
    const watcher = await Client.connect();
    for (const fields of [{}, { wgPublicKey: null }]) {
      const id = hexID();
      client.send({ register: { nodeID: id, ...fields } });
      expect((await client.reply()).registerAck?.nodeID).toBe(id);
      const record = (await discovered(watcher)).get(id)!;
      expect(record.wgPublicKey).toBeNull();
      expect(Object.keys(record).sort()).toEqual(["endpoints", "lastSeen", "natType", "nodeID", "wgPublicKey"]);
    }
    watcher.close();
    client.close();
  });

  test("the peers view shows the start of a wgPublicKey, or null without one", async () => {
    const view = async (id: string) => {
      const response = await fetch(url.replace("ws:", "http:").replace("/ws", "/peers"));
      const { peers } = (await response.json()) as Message;
      return peers.find((peer: Message) => peer.nodeID === `${id.slice(0, 16)}...`);
    };
    const key = hexID();
    for (const [fields, wgPublicKey] of [
      [{ wgPublicKey: key }, `${key.slice(0, 16)}...`],
      [{ wgPublicKey: null }, null],
      [{}, null],
    ] as const) {
      const client = await Client.connect();
      const id = hexID();
      client.send(registration(id, fields));
      await client.reply();
      expect(await view(id)).toMatchObject({ displayName: "test", wgPublicKey });
      client.close();
    }
  });
});

// The registrations of today's clients, each built from the code named.
const SIGNATURE = "5".repeat(128);

/** node/src/relay.rs register_signed with NodeCapabilities (protocol/src/hardware.rs), every
 * optional field sent, and the longest load-out docs/device-model-matrix.md recommends (I). */
const nodeRegistration = (id: string): Message => ({
  register: {
    nodeID: id,
    publicKey: id,
    displayName: "Ultra Studio cluster (2x M3 Ultra 512GB)",
    capabilities: {
      hardware: {
        chipFamily: "intelCPU",
        chipName: "Intel(R) Xeon(R) Platinum 8480C CPU @ 2.00GHz",
        totalRAMGB: 503.53125762939453,
        gpuCoreCount: 0,
        memoryBandwidthGBs: 819.2,
        tier: 1,
        gpuBackend: "vulkan",
        platform: "windows",
        gpuVRAMGB: 95.99,
      },
      loadedModels: ["deepseek/deepseek-chat-v3.1"],
      maxModelSizeGB: 377.6484432220459,
      isAvailable: true,
      swappableModels: [
        "qwen/qwen3-coder",
        "z-ai/glm-4.6",
        "qwen/qwen3-235b-a22b-2507",
        "meta-llama/llama-3.1-405b-instruct",
        "openai/gpt-oss-120b",
        "meta-llama/llama-3.3-70b-instruct",
        "meta-llama/llama-3.1-8b-instruct",
      ],
      maxConcurrentRequests: 6,
      effectiveContext: 131072,
      onACPower: true,
      backendSlotsBusy: 1,
      backendSlotsTotal: 6,
    },
    signature: SIGNATURE,
  },
});

/** RelayClient.swift register(capabilities:) with WANManager currentCapabilities(), an exo
 * back end with two models and a loaded speech model. */
const macRegistration = (id: string): Message => ({
  register: {
    nodeID: id,
    publicKey: id,
    wgPublicKey: hexID(),
    displayName: "tailors-mac-studio-ultra.local",
    capabilities: {
      hardware: {
        chipFamily: "m3Ultra",
        chipName: "Apple M3 Ultra",
        totalRAMGB: 512,
        gpuCoreCount: 80,
        memoryBandwidthGBs: 819,
        tier: 1,
      },
      loadedModels: ["moonshotai/kimi-k2.6", "z-ai/glm-5.3-flash"],
      maxModelSizeGB: 460.8,
      isAvailable: true,
      audioCapabilities: [{ capability: "audio.transcribe.v1", model: "whisper-large-v3-turbo", languages: ["pt", "en"] }],
    },
    signature: SIGNATURE,
  },
});

/** gateway/src/relay_client.rs make_register_payload with gateway.toml's display_name. */
const gatewayRegistration = (id: string): Message => ({
  register: {
    nodeID: id,
    publicKey: id,
    displayName: "teale-gateway",
    capabilities: {
      hardware: {
        chipFamily: "gatewayVirtual",
        chipName: "gateway.teale.com",
        totalRAMGB: 0.0,
        gpuCoreCount: 0,
        memoryBandwidthGBs: 0.0,
        tier: 0,
        gpuBackend: "cpu",
        platform: "gateway",
      },
      loadedModels: [],
      maxModelSizeGB: 0.0,
      isAvailable: true,
      maxConcurrentRequests: 0,
    },
    signature: SIGNATURE,
  },
});

/** JSONEncoder writes "/" as "\/", and the Mac app sends a binary message. */
const swiftEncoded = (message: Message) => Buffer.from(JSON.stringify(message).replaceAll("/", "\\/"));

describe("the registrations of today's clients", () => {
  const clients: [string, (id: string) => Message, (message: Message) => string | Buffer][] = [
    ["node", nodeRegistration, JSON.stringify],
    ["Mac app", macRegistration, swiftEncoded],
    ["gateway", gatewayRegistration, JSON.stringify],
  ];

  for (const [name, build, encode] of clients) {
    test(`the ${name}'s is accepted, handed out unchanged and far under every limit`, async () => {
      const client = await Client.connect();
      const id = hexID();
      const message = build(id);
      const encoded = encode(message);
      client.sendRaw(encoded);
      expect((await client.reply()).registerAck?.nodeID).toBe(id);
      client.sendRaw(encoded); // the periodic refresh
      expect((await client.reply()).registerAck?.nodeID).toBe(id);

      const { publicKey, wgPublicKey = null, displayName, capabilities } = message.register;
      const watcher = await Client.connect();
      expect((await discovered(watcher)).get(id)).toMatchObject({ publicKey, wgPublicKey, displayName, capabilities });

      const models = [...capabilities.loadedModels, ...(capabilities.swappableModels ?? [])];
      const room = Math.min(
        LIMITS.registrationBytes / Buffer.byteLength(encoded),
        LIMITS.displayNameBytes / jsonBytes(displayName),
        LIMITS.publicKeyBytes / jsonBytes(publicKey),
        LIMITS.capabilitiesBytes / jsonBytes(capabilities),
        LIMITS.models / models.length,
        ...models.map((model) => LIMITS.modelNameBytes / jsonBytes(model)),
      );
      expect(room).toBeGreaterThan(3);
      client.close();
      watcher.close();
    });
  }
});

describe("relay message limits", () => {
  async function pair() {
    const sender = await Client.connect();
    const target = await Client.connect();
    const ids = { fromNodeID: hexID(), toNodeID: hexID() };
    await sender.register(ids.fromNodeID);
    await target.register(ids.toNodeID);
    return { sender, target, ids };
  }

  /** A forwarded message that is `bytes` long as the relay sends it on. */
  function forwarded(kind: string, ids: Message, bytes: number): Message {
    const empty = { [kind]: { ...ids, sessionID: "s-1", data: "" } };
    return { [kind]: { ...ids, sessionID: "s-1", data: "A".repeat(bytes - jsonBytes(empty)) } };
  }

  test("a translated request and a message just under the socket limit arrive whole and unchanged", async () => {
    const { sender, target, ids } = await pair();
    // A spreadsheet of 1,000 rows of 512 cells, in a tool call of a request to the
    // gateway's /v1/messages. The gateway passes the call's input on as a text
    // (gateway/src/handlers/messages.rs), so every quote in it is escaped once
    // more inside the envelope, and the whole is sent in base64.
    const rows = Array.from({ length: 1000 }, (_, row) => Array.from({ length: 512 }, (_, cell) => ((row + cell) % 3 ? "N" : "Y")));
    const model = "qwen/qwen3-8b";
    const asked = {
      model,
      max_tokens: 256,
      messages: [
        { role: "user", content: "Fill in the sheet." },
        { role: "assistant", content: [{ type: "tool_use", id: "call-1", name: "write_rows", input: { rows } }] },
        { role: "user", content: [{ type: "tool_result", tool_use_id: "call-1", content: "done" }] },
      ],
    };
    expect(jsonBytes(asked)).toBeLessThan(2 * 1024 * 1024); // what the gateway takes
    const call = { id: "call-1", type: "function", function: { name: "write_rows", arguments: JSON.stringify({ rows }) } };
    const request = {
      model,
      max_tokens: 256,
      messages: [
        { role: "user", content: "Fill in the sheet." },
        { role: "assistant", content: null, tool_calls: [call] },
        { role: "tool", tool_call_id: "call-1", content: "done" },
      ],
      stream: true,
      stream_options: { include_usage: true },
    };
    const envelope = { inferenceRequest: { _0: { requestID: crypto.randomUUID(), request, streaming: true } } };
    const data = Buffer.from(JSON.stringify(envelope)).toString("base64");
    const translated = { relayData: { ...ids, sessionID: crypto.randomUUID(), data } };
    expect(jsonBytes(translated)).toBeGreaterThan(4_090_000);

    for (const message of [translated, forwarded("relayData", ids, LIMITS.socketMessageBytes - 1)]) {
      sender.send(message);
      // A discover answer comes next only if no error is waiting for the sender.
      sender.send({ discover: { requestingNodeID: ids.fromNodeID } });
      expect((await sender.reply()).error).toBeUndefined();
      expect(Bun.deepEquals(await target.reply(), message)).toBe(true);
    }
    sender.close();
    target.close();
  }, 30_000);

  test("the depth of a forwarded message: delivered at the limit, refused over it", async () => {
    const { sender, target, ids } = await pair();
    for (const kind of FORWARDED) {
      const of = (levels: number) =>
        `{"${kind}":${JSON.stringify({ ...ids, sessionID: "s-1" }).slice(0, -1)},"data":${"[".repeat(levels)}${"]".repeat(levels)}}}`;
      // The message's own object is the first level.
      for (const levels of [LIMITS.depth, 100_000]) {
        sender.sendRaw(of(levels));
        expect(await sender.reply()).toEqual({
          error: { code: "message_too_large", message: `${kind}: more than ${LIMITS.depth} levels deep` },
        });
      }
      // The first message the target gets is the last one sent.
      sender.sendRaw(of(LIMITS.depth - 1));
      expect(await target.reply()).toEqual(JSON.parse(of(LIMITS.depth - 1)));
    }
    sender.close();
    target.close();
  });

  test("large chat and speech messages of today's clients are delivered", async () => {
    const { sender, target, ids } = await pair();
    const relayData = (bytes: number) => ({
      relayData: { ...ids, sessionID: crypto.randomUUID(), data: Buffer.alloc(bytes, 0xff).toString("base64") },
    });
    // The gateway takes chat requests up to 2 MiB (axum's default) and wraps
    // them in an inferenceRequest.
    const chat = JSON.stringify(relayData(2 * 1024 * 1024 + 4096));
    // 30 seconds of speech: 960,000 bytes in base64 in an encrypted message.
    // Swift writes every "/" of the outer base64 as "\/".
    const speech = swiftEncoded(relayData((960_000 / 3) * 4 + 4096));
    for (const message of [chat, speech]) {
      sender.sendRaw(message);
      expect(Bun.deepEquals(await target.reply(), JSON.parse(message.toString()))).toBe(true);
    }
    sender.close();
    target.close();
  }, 30_000);

  test("a message over the socket limit ends that connection only", async () => {
    // Set, not left to the runtime, whose default may change.
    expect(socketMessageLimit).toBe(LIMITS.socketMessageBytes);
    const other = await Client.connect();
    const otherID = hexID();
    await other.register(otherID);

    const client = await Client.connect();
    client.sendRaw("x".repeat(LIMITS.socketMessageBytes));
    expect((await client.reply()).error?.code).toBe("invalid_json");
    client.sendRaw("x".repeat(LIMITS.socketMessageBytes + 1));
    await client.closed;

    const next = await Client.connect();
    expect((await discovered(next)).has(otherID)).toBe(true);
    other.close();
    next.close();
  }, 30_000);

  test("an unknown kind is answered cut short", async () => {
    const client = await Client.connect();
    client.send({ ["k".repeat(1000)]: {} });
    expect((await client.reply()).error).toEqual({
      code: "unsupported_message",
      message: `Unsupported relay message: ${"k".repeat(64)}`,
    });
    client.close();
  });
});
