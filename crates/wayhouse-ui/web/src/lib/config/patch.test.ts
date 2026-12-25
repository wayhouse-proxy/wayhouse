import { describe, expect, it } from "vitest";
import { diff, parseText, patchText } from "./patch";

const FILE = `# fleet edge, eu
settings:
  workers: 2   # one per core
  admin:
    listen: "127.0.0.1:9901"   # loopback only
  mystery_key: keep-me

pools:
  # the default pool
  - name: eu
    targets: ["10.0.0.1:25565"]
listeners:
  - name: mc
    bind: "0.0.0.0:25565"
    pool: eu
`;

const edit = (fn: (v: any) => void, text = FILE) => {
  const before = parseText(text).value as any;
  const after = structuredClone(before);
  fn(after);
  return patchText(text, before, after);
};

describe("patchText", () => {
  it("round trips a form edit with comments, key order and unknown keys intact (RF-3)", () => {
    const out = edit((v) => (v.settings.workers = 4));
    expect(out).toBe(FILE.replace("workers: 2   #", "workers: 4 #").replace('"127.0.0.1:9901"   #', '"127.0.0.1:9901" #'));
  });

  it("an edit that changes nothing returns the text byte for byte", () => {
    expect(edit(() => {})).toBe(FILE);
  });

  it("keeps unknown keys the form never saw", () => {
    expect(parseText(edit((v) => (v.pools[0].name = "us"))).value).toMatchObject({ settings: { mystery_key: "keep-me" } });
  });

  it("adds a key at the end of its map and creates a missing parent", () => {
    const out = edit((v) => {
      v.settings.gossip = { bind: "0.0.0.0:7946" };
      v.settings.geo_db = "/db.mmdb";
    });
    expect(parseText(out).value).toMatchObject({ settings: { gossip: { bind: "0.0.0.0:7946" }, geo_db: "/db.mmdb" } });
    expect(out).toContain("# loopback only");
  });

  it("deletes a cleared field and keeps the rest", () => {
    const out = edit((v) => (v.settings.workers = undefined));
    expect(out).not.toContain("workers");
    expect(out).toContain("# loopback only");
  });

  it("appends and removes list items without touching their neighbours", () => {
    const added = edit((v) => v.listeners.push({ name: "udp", bind: "0.0.0.0:19132", protocol: "udp" }));
    expect(added).toContain("# the default pool");
    expect(parseText(added).value).toMatchObject({ listeners: [{ name: "mc" }, { name: "udp", protocol: "udp" }] });
    const removed = edit((v) => v.listeners.pop());
    expect(parseText(removed).value).toMatchObject({ listeners: [] });
  });

  it("starts a document from empty text", () => {
    expect(parseText(patchText("", {}, { settings: { workers: 1 } })).value).toEqual({ settings: { workers: 1 } });
  });

  it("refuses text that does not parse instead of overwriting it", () => {
    expect(() => patchText("a: [1,", {}, { a: 2 })).toThrow();
  });
});

describe("diff", () => {
  it("is empty for equal values and names only the changed path", () => {
    expect(diff({ a: { b: 1, c: 2 } }, { a: { b: 1, c: 2 } })).toEqual([]);
    expect(diff({ a: { b: 1, c: 2 } }, { a: { b: 1, c: 3 } })).toEqual([{ kind: "set", path: ["a", "c"], value: 3 }]);
  });
});

describe("anchors and aliases", () => {
  const editOf = (text: string, change: (v: any) => void) => {
    const before = parseText(text).value;
    // Not structuredClone: it keeps aliased objects shared, and then expects the bug this looks for.
    const after = JSON.parse(JSON.stringify(before));
    change(after);
    const out = patchText(text, before, after);
    expect(parseText(out).value).toEqual(after);
    return out;
  };
  const SHARED = `x-hc: &hc
  interval_ms: 1000
  rise: 3
pools:
  - name: a # first
    health_check: *hc
  - name: b
    health_check: *hc
`;
  const IN_POOL = `pools:
  - name: a
    health_check: &hc { interval_ms: 1000, rise: 3 }
  - name: b
    health_check: *hc
`;

  it("keeps them when the edit does not touch what they share", () => {
    const out = editOf(SHARED, (v) => (v.pools[1].name = "c"));
    expect(out).toContain("&hc");
    expect(out.match(/\*hc/g)).toHaveLength(2);
  });

  it("an edit below an alias changes that place only and keeps the other keys", () => {
    expect(editOf(SHARED, (v) => (v.pools[0].health_check.interval_ms = 2000))).toContain("# first");
    editOf(SHARED, (v) => delete v.pools[0].health_check.rise);
    editOf("x: &x\n  a: {b: 1, c: 2}\npools:\n  - y: *x\n", (v) => (v.pools[0].y.a.b = 5));
  });

  it("an edit of the anchored value leaves the places that alias it alone", () => {
    editOf(IN_POOL, (v) => (v.pools[0].health_check.interval_ms = 2000));
    editOf(IN_POOL, (v) => delete v.pools[0].health_check);
    editOf(IN_POOL, (v) => v.pools.splice(0, 1));
  });

  it("an alias without its anchor is a parse error, not an exception", () => {
    expect(parseText("a: *nope").error).toMatch(/nope/);
  });
});
