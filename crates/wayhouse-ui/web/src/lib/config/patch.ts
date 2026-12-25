import { isMap, isScalar, isSeq, parseDocument, visit, type Document } from "yaml";

export type Path = (string | number)[];
type Op = { kind: "set"; path: Path; value: unknown } | { kind: "delete"; path: Path };

const isObject = (v: unknown): v is Record<string, unknown> => typeof v === "object" && v !== null && !Array.isArray(v);

/**
 * The minimal set and delete operations that turn `before` into `after`. Unchanged values
 * produce nothing, which is what keeps their comments, quoting and key order in the file.
 * An `undefined` value (a cleared field) deletes the key.
 */
export function diff(before: unknown, after: unknown, path: Path = [], ops: Op[] = []): Op[] {
  if (isObject(before) && isObject(after)) {
    for (const [k, v] of Object.entries(after)) {
      if (v === undefined) {
        if (k in before) ops.push({ kind: "delete", path: [...path, k] });
      } else if (!(k in before)) ops.push({ kind: "set", path: [...path, k], value: v });
      else diff(before[k], v, [...path, k], ops);
    }
    for (const k of Object.keys(before)) if (!(k in after)) ops.push({ kind: "delete", path: [...path, k] });
  } else if (Array.isArray(before) && Array.isArray(after)) {
    const common = Math.min(before.length, after.length);
    for (let i = 0; i < common; i++) diff(before[i], after[i], [...path, i], ops);
    for (let i = common; i < after.length; i++) ops.push({ kind: "set", path: [...path, i], value: after[i] });
    for (let i = before.length - 1; i >= common; i--) ops.push({ kind: "delete", path: [...path, i] });
  } else if (JSON.stringify(before) !== JSON.stringify(after)) {
    ops.push({ kind: "set", path, value: after });
  }
  return ops;
}

function apply(doc: Document, ops: Op[]) {
  for (const op of ops) {
    if (op.kind === "delete") {
      doc.deleteIn(op.path);
      continue;
    }
    if (op.path.length === 0) {
      doc.contents = doc.createNode(op.value);
      continue;
    }
    // A missing parent (a new `settings.admin`) is created by setIn; a null one (a key with no value) is replaced.
    const parent = doc.getIn(op.path.slice(0, -1), true);
    if (parent !== undefined && !isMap(parent) && !isSeq(parent) && op.path.length > 1)
      doc.setIn(op.path.slice(0, -1), doc.createNode({}));
    // A scalar is updated in place so its trailing comment stays with it.
    const node = doc.getIn(op.path, true);
    if (isScalar(node) && (op.value === null || typeof op.value !== "object")) node.value = op.value;
    else doc.setIn(op.path, doc.createNode(op.value));
  }
}

/** Writes every alias out as a copy of what it stands for, so each place can change on its own. */
function expandAliases(doc: Document) {
  visit(doc, {
    Alias: (_key, alias) => {
      const target = alias.resolve(doc);
      if (!target) throw new Error(`Unresolved alias: ${alias.source}`);
      return target.clone() as typeof target;
    },
  });
  visit(doc, {
    Node: (_key, node) => {
      if ("anchor" in node) node.anchor = undefined;
    },
  });
}

/**
 * Applies the form's edit (`before` to `after`, both plain values) to the YAML text and returns the new
 * text. Comments, key order and keys the form does not know are kept; the writer normalises spacing
 * inside a line (one space before a trailing comment). Anchors and aliases stay too, unless the edit touches
 * what they share: then they are written out, so that only the edited place changes.
 * shortcut: a sequence item inserted in the middle shifts the items after it, so their comments move with the index, not the item; fine for the forms, revisit if a list gets per-item comments in practice.
 */
export function patchText(text: string, before: unknown, after: unknown): string {
  const ops = diff(before, after);
  if (ops.length === 0) return text;
  const patched = (expand: boolean) => {
    const doc: Document = parseDocument(text);
    if (doc.errors.length) throw new Error(doc.errors[0].message);
    if (doc.contents === null) doc.contents = doc.createNode({});
    if (expand) expandAliases(doc);
    apply(doc, ops);
    return doc.toString({ flowCollectionPadding: false });
  };
  if (!hasAlias(text)) return patched(false);
  try {
    const out = patched(false);
    const { value, error } = parseText(out);
    if (!error && diff(value, after).length === 0) return out;
  } catch {
    // The edit went through an alias or removed the anchor of one.
  }
  return patched(true);
}

function hasAlias(text: string): boolean {
  let found = false;
  visit(parseDocument(text), {
    Alias: () => {
      found = true;
      return visit.BREAK;
    },
  });
  return found;
}

export function parseText(text: string): { value: unknown; error: string | null } {
  const doc = parseDocument(text);
  if (doc.errors.length) return { value: null, error: doc.errors[0].message };
  try {
    return { value: doc.toJS() ?? {}, error: null };
  } catch (e) {
    // An alias without its anchor only shows here.
    return { value: null, error: e instanceof Error ? e.message : String(e) };
  }
}
