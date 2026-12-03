import type { NetItem } from "./api.js";

// Network explorer search: kinds, and matching search results to what was typed.

type Kind = NetItem["kind"];

export const KIND_LABEL: Record<Kind, string> = {
  vpc: "VPC",
  subnet: "Subnet",
  sg: "SG",
  alb: "ALB",
  nlb: "NLB",
  gwlb: "GWLB",
  clb: "CLB",
  tg: "TG",
  igw: "IGW",
  nat: "NAT",
};

/** Words that pick a kind, besides its label. */
const KIND_WORDS: Record<Kind, string[]> = {
  vpc: ["vpc"],
  subnet: ["subnet"],
  sg: ["sg", "security group", "securitygroup", "firewall"],
  alb: ["alb", "application", "load balancer", "elb", "lb"],
  nlb: ["nlb", "network", "load balancer", "elb", "lb"],
  gwlb: ["gwlb", "gateway load balancer", "elb", "lb"],
  clb: ["clb", "classic", "load balancer", "elb", "lb"],
  tg: ["tg", "target group", "targetgroup"],
  igw: ["igw", "internet gateway", "gateway"],
  nat: ["nat", "nat gateway", "gateway"],
};

export const KIND_TINT: Record<Kind, string> = {
  vpc: "bg-sky-500/15 text-sky-700 dark:text-sky-300",
  subnet: "bg-sky-500/10 text-sky-700 dark:text-sky-300",
  sg: "bg-rose-500/15 text-rose-700 dark:text-rose-300",
  alb: "bg-violet-500/15 text-violet-700 dark:text-violet-300",
  nlb: "bg-indigo-500/15 text-indigo-700 dark:text-indigo-300",
  gwlb: "bg-indigo-500/10 text-indigo-700 dark:text-indigo-300",
  clb: "bg-violet-500/10 text-violet-700 dark:text-violet-300",
  tg: "bg-amber-500/15 text-amber-700 dark:text-amber-300",
  igw: "bg-teal-500/15 text-teal-700 dark:text-teal-300",
  nat: "bg-teal-500/10 text-teal-700 dark:text-teal-300",
};

/** Order of kinds among equally good matches: what traffic enters first. */
const KIND_ORDER: Kind[] = ["alb", "nlb", "clb", "gwlb", "tg", "sg", "vpc", "subnet", "igw", "nat"];

/** Lower is better; null when a word is missing. Every word must match somewhere. */
function score(item: NetItem, words: string[]): number | null {
  const name = item.name.toLowerCase();
  const kinds = [KIND_LABEL[item.kind].toLowerCase(), ...KIND_WORDS[item.kind]];
  const rest = [
    item.id,
    item.detail,
    item.vpc ?? "",
    item.profile,
    item.account,
    item.region,
    ...item.terms,
  ].map((s) => s.toLowerCase());
  let total = 0;
  for (const w of words) {
    if (name === w) total += 0;
    else if (name.startsWith(w)) total += 1;
    else if (name.includes(w)) total += 2;
    else if (kinds.some((k) => k === w)) total += 2.5;
    else if (rest.some((s) => s.includes(w))) total += 3;
    else if (kinds.some((k) => k.startsWith(w))) total += 4;
    else return null;
  }
  return total;
}

/** Results matching `query` (words in any order), best first, at most `limit`. */
export function search(items: NetItem[], query: string, limit = 300): NetItem[] {
  const words = query.toLowerCase().split(/\s+/).filter(Boolean);
  const scored: { item: NetItem; score: number }[] = [];
  for (const item of items) {
    const s = words.length ? score(item, words) : 0;
    if (s !== null) scored.push({ item, score: s });
  }
  scored.sort(
    (a, b) =>
      a.score - b.score ||
      KIND_ORDER.indexOf(a.item.kind) - KIND_ORDER.indexOf(b.item.kind) ||
      a.item.name.localeCompare(b.item.name),
  );
  return scored.slice(0, limit).map((s) => s.item);
}

export const itemKey = (i: NetItem) => `${i.account}|${i.kind}|${i.id}`;
