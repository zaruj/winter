import type { FlowEdge, FlowNode, FlowUpdate } from "./api.js";

// Lays out a record's flow graph left to right: one column per hop, each node centred on the
// nodes it leads to, so the paths read like a tree. A node reached from several places (a target
// group behind two listeners) sits under its first parent; the other edges are drawn as well.

export const NODE_W = 232;
export const NODE_H = 56;
export const COL_GAP = 150;
export const ROW_GAP = 12;
export const PAD = 16;

export interface Placed {
  node: FlowNode;
  x: number;
  y: number;
  /** Row in the layout, fractional for parents centred on their children. */
  row: number;
}

export interface Layout {
  placed: Map<string, Placed>;
  /** Tree parent of each node (its first edge in). */
  parent: Map<string, string>;
  /** Tree children, in order. */
  children: Map<string, string[]>;
  width: number;
  height: number;
}

/** Applies an update: nodes sent again replace the earlier ones; edges are added once. */
export function merge(
  nodes: Map<string, FlowNode>,
  edges: FlowEdge[],
  update: FlowUpdate,
): { nodes: Map<string, FlowNode>; edges: FlowEdge[] } {
  const next = new Map(nodes);
  for (const n of update.nodes) next.set(n.id, n);
  const seen = new Set(edges.map((e) => `${e.from}\n${e.to}`));
  const added = update.edges.filter((e) => !seen.has(`${e.from}\n${e.to}`));
  return { nodes: next, edges: added.length ? [...edges, ...added] : edges };
}

export function layout(nodes: Map<string, FlowNode>, edges: FlowEdge[]): Layout {
  const parent = new Map<string, string>();
  const children = new Map<string, string[]>();
  for (const e of edges) {
    const from = nodes.get(e.from);
    const to = nodes.get(e.to);
    if (!from || !to || parent.has(e.to) || to.depth <= from.depth) continue;
    parent.set(e.to, e.from);
    children.set(e.from, [...(children.get(e.from) ?? []), e.to]);
  }

  const rows = new Map<string, number>();
  let next = 0;
  const place = (id: string): number => {
    const kids = children.get(id) ?? [];
    let row: number;
    if (!kids.length) row = next++;
    else {
      const r = kids.map(place);
      row = (r[0] + r[r.length - 1]) / 2;
    }
    rows.set(id, row);
    return row;
  };
  for (const n of nodes.values()) if (!parent.has(n.id)) place(n.id);

  const placed = new Map<string, Placed>();
  let width = 0;
  let height = 0;
  for (const n of nodes.values()) {
    const row = rows.get(n.id) ?? 0;
    const x = PAD + n.depth * (NODE_W + COL_GAP);
    const y = PAD + row * (NODE_H + ROW_GAP);
    placed.set(n.id, { node: n, x, y, row });
    width = Math.max(width, x + NODE_W + PAD);
    height = Math.max(height, y + NODE_H + PAD);
  }
  return { placed, parent, children, width, height };
}

/** A cubic curve from the right side of `a` to the left side of `b`. */
export function edgePath(a: Placed, b: Placed): string {
  const x1 = a.x + NODE_W;
  const y1 = a.y + NODE_H / 2;
  const x2 = b.x;
  const y2 = b.y + NODE_H / 2;
  const bend = Math.max(40, (x2 - x1) / 2);
  return `M ${x1} ${y1} C ${x1 + bend} ${y1}, ${x2 - bend} ${y2}, ${x2} ${y2}`;
}

/** Nodes of the same column as `id`, top to bottom. */
export function column(l: Layout, id: string): string[] {
  const depth = l.placed.get(id)?.node.depth;
  return [...l.placed.values()]
    .filter((p) => p.node.depth === depth)
    .sort((a, b) => a.row - b.row)
    .map((p) => p.node.id);
}

/** Where `h` `j` `k` `l` go from `id`: parent, next / previous in the column, first child. */
export function step(
  l: Layout,
  id: string,
  key: "h" | "j" | "k" | "l",
): string {
  if (key === "h") return l.parent.get(id) ?? id;
  if (key === "l") {
    const kids = l.children.get(id) ?? [];
    // The middle child, so the view stays where the eye is.
    return kids[Math.floor((kids.length - 1) / 2)] ?? id;
  }
  const col = column(l, id);
  const at = col.indexOf(id);
  const to = key === "j" ? at + 1 : at - 1;
  return col[Math.max(0, Math.min(col.length - 1, to))] ?? id;
}
