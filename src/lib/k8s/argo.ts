import type { AppRef, AppSummary } from './api.js';

// Argo CD apps in the cluster view: app-of-apps tree order and status colours.

export const appKey = (a: AppRef) => `${a.namespace}/${a.name}`;

/** An app with how deep it sits under app-of-apps parents (0 for top-level apps). */
export interface AppRow extends AppSummary {
	depth: number;
}

/**
 * Parents first, each followed by the apps it manages (recursively), as the Argo CD UI's tree
 * shows them. Apps no listed app manages are top level. A child listed under two parents shows
 * under the first; cycles are cut.
 */
export function treeOrder(apps: AppSummary[]): AppRow[] {
	const byKey = new Map(apps.map((a) => [appKey(a), a]));
	const managed = new Set(apps.flatMap((a) => a.children.map(appKey)).filter((k) => byKey.has(k)));
	const out: AppRow[] = [];
	const placed = new Set<string>();
	const visit = (app: AppSummary, depth: number) => {
		const key = appKey(app);
		if (placed.has(key)) return;
		placed.add(key);
		out.push({ ...app, depth });
		for (const child of app.children) {
			const found = byKey.get(appKey(child));
			if (found) visit(found, depth + 1);
		}
	};
	for (const app of apps) if (!managed.has(appKey(app))) visit(app, 0);
	// Apps only reachable through a cycle.
	for (const app of apps) visit(app, 0);
	return out;
}

/** Every app below `app` (children, their children, ...), without repeats. */
export function descendants(app: AppSummary, apps: AppSummary[]): AppRef[] {
	const byKey = new Map(apps.map((a) => [appKey(a), a]));
	const seen = new Set([appKey(app)]);
	const out: AppRef[] = [];
	const walk = (a: AppSummary) => {
		for (const child of a.children) {
			const key = appKey(child);
			if (seen.has(key)) continue;
			seen.add(key);
			out.push(child);
			const found = byKey.get(key);
			if (found) walk(found);
		}
	};
	walk(app);
	return out;
}

export const syncDot: Record<string, string> = {
	Synced: 'bg-emerald-500',
	OutOfSync: 'bg-amber-500'
};

export const healthDot: Record<string, string> = {
	Healthy: 'bg-emerald-500',
	Progressing: 'bg-sky-500',
	Degraded: 'bg-red-500',
	Missing: 'bg-amber-500',
	Suspended: 'bg-muted-foreground/50'
};

export const phaseTone: Record<string, string> = {
	Running: 'text-sky-600 dark:text-sky-400',
	Terminating: 'text-amber-600 dark:text-amber-400',
	Failed: 'text-red-600 dark:text-red-400',
	Error: 'text-red-600 dark:text-red-400'
};

/** A commit as Argo CD shows it: the first 7 characters of a SHA; tags and versions as they are. */
export const shortRevision = (r: string | null) => (r && /^[0-9a-f]{40}$/.test(r) ? r.slice(0, 7) : (r ?? '-'));
