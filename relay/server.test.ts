import { beforeAll, describe, expect, test } from "bun:test";
import { mkdtempSync } from "node:fs";
import { createServer } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";

// server.ts starts listening when it is imported, on PORT, and writes its
// event log to RELAY_LOG_DIR; both are read at module load.
let url = "";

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
  await import("./server.ts");
});

type Message = Record<string, any>;

const isBroadcast = (message: Message) => "peerJoined" in message || "peerLeft" in message;

class Client {
  private ws: WebSocket;
  private queue: Message[] = [];
  private waiting: ((message: Message) => void) | null = null;

  private constructor(ws: WebSocket) {
    this.ws = ws;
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
    this.ws.send(JSON.stringify(message));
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
