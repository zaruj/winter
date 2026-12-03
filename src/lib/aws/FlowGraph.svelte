<script lang="ts">
	import { plain } from '#lib/keys.svelte.js';
	import CircleAlert from '@lucide/svelte/icons/circle-alert';
	import Cloud from '@lucide/svelte/icons/cloud';
	import CornerUpRight from '@lucide/svelte/icons/corner-up-right';
	import DoorOpen from '@lucide/svelte/icons/door-open';
	import EthernetPort from '@lucide/svelte/icons/ethernet-port';
	import Globe from '@lucide/svelte/icons/globe';
	import Layers from '@lucide/svelte/icons/layers';
	import LayoutGrid from '@lucide/svelte/icons/layout-grid';
	import MapPin from '@lucide/svelte/icons/map-pin';
	import Network from '@lucide/svelte/icons/network';
	import Plug from '@lucide/svelte/icons/plug';
	import Route from '@lucide/svelte/icons/route';
	import Server from '@lucide/svelte/icons/server';
	import Shield from '@lucide/svelte/icons/shield';
	import SquareDashed from '@lucide/svelte/icons/square-dashed';
	import Zap from '@lucide/svelte/icons/zap';
	import { tick, type Component } from 'svelte';
	import type { FlowEdge, FlowKind, FlowNode, FlowTone, PathState, Reach, Simulation } from './api.js';
	import { COL_GAP, edgePath, layout, NODE_H, NODE_W, step } from './flow.js';
	import { TONE_DOT } from './tone.js';

	// A flow graph, left to right: a Route 53 record's or a network explorer resource's. With a
	// simulation, the path it takes is lit, the hops where it stops are red, the rest dimmed.
	// Keys (through `handleKey`): h j k l (or arrows) move between nodes, g to the first.

	let {
		nodes,
		edges,
		sim = null,
		selected = $bindable(null)
	}: {
		nodes: Map<string, FlowNode>;
		edges: FlowEdge[];
		sim?: Simulation | null;
		selected?: string | null;
	} = $props();

	let scroller: HTMLElement | undefined = $state();

	const l = $derived(layout(nodes, edges));
	const current = $derived(selected ? nodes.get(selected) : undefined);
	const reach = $derived(new Map(sim?.nodes.map((v) => [v.id, v]) ?? []));
	const paths = $derived(new Map(sim?.edges.map((e) => [`${e.from}>${e.to}`, e]) ?? []));
	const verdict = $derived(selected ? reach.get(selected) : undefined);

	$effect(() => {
		if (!selected || !nodes.has(selected)) selected = nodes.keys().next().value ?? null;
	});

	const ICONS: Record<FlowKind, Component> = {
		record: Globe,
		host: Globe,
		loadbalancer: Network,
		listener: Plug,
		targetgroup: Layers,
		instance: Server,
		ip: MapPin,
		interface: EthernetPort,
		lambda: Zap,
		service: Cloud,
		action: CornerUpRight,
		note: CircleAlert,
		vpc: SquareDashed,
		subnet: LayoutGrid,
		securitygroup: Shield,
		gateway: DoorOpen,
		route: Route
	};

	/** Icon colour per kind: identity only; health is the dot and the edges. */
	const KIND_TINT: Record<FlowKind, string> = {
		record: 'text-sky-600 dark:text-sky-400 bg-sky-500/10',
		host: 'text-muted-foreground bg-muted',
		loadbalancer: 'text-violet-600 dark:text-violet-400 bg-violet-500/10',
		listener: 'text-violet-600 dark:text-violet-400 bg-violet-500/10',
		targetgroup: 'text-amber-600 dark:text-amber-400 bg-amber-500/10',
		instance: 'text-emerald-600 dark:text-emerald-400 bg-emerald-500/10',
		ip: 'text-emerald-600 dark:text-emerald-400 bg-emerald-500/10',
		interface: 'text-emerald-600 dark:text-emerald-400 bg-emerald-500/10',
		lambda: 'text-orange-600 dark:text-orange-400 bg-orange-500/10',
		service: 'text-muted-foreground bg-muted',
		action: 'text-muted-foreground bg-muted',
		note: 'text-amber-600 dark:text-amber-400 bg-amber-500/10',
		vpc: 'text-sky-600 dark:text-sky-400 bg-sky-500/10',
		subnet: 'text-sky-600 dark:text-sky-400 bg-sky-500/10',
		securitygroup: 'text-rose-600 dark:text-rose-400 bg-rose-500/10',
		gateway: 'text-teal-600 dark:text-teal-400 bg-teal-500/10',
		route: 'text-muted-foreground bg-muted'
	};

	const EDGE_STROKE: Record<FlowTone | 'none', string> = {
		ok: 'stroke-emerald-500',
		pending: 'stroke-amber-500',
		bad: 'stroke-red-500',
		off: 'stroke-muted-foreground/50',
		none: 'stroke-sky-500'
	};
	/** Into another account, when health does not colour the edge. */
	const CROSS_STROKE = 'stroke-violet-500';

	const PATH_STROKE: Record<PathState, string> = {
		taken: 'stroke-emerald-500',
		maybe: 'stroke-amber-500',
		blocked: 'stroke-red-500',
		skipped: 'stroke-muted-foreground/40'
	};

	const REACH_NODE: Record<Reach, string> = {
		pass: 'border-emerald-500/70',
		blocked: 'border-red-500 ring-2 ring-red-500/50 bg-red-500/10',
		unknown: 'border-amber-500/70 border-dashed',
		ends: 'border-sky-500/70',
		unreached: 'opacity-35'
	};

	const REACH_LABEL: Record<Reach, string> = {
		pass: 'passes',
		blocked: 'blocked',
		unknown: 'not sure',
		ends: 'ends here',
		unreached: 'not reached'
	};

	const REACH_TEXT: Record<Reach, string> = {
		pass: 'text-emerald-600 dark:text-emerald-400',
		blocked: 'text-red-600 dark:text-red-400',
		unknown: 'text-amber-600 dark:text-amber-400',
		ends: 'text-sky-600 dark:text-sky-400',
		unreached: 'text-muted-foreground'
	};

	export async function select(id: string) {
		selected = id;
		await tick();
		scroller?.querySelector(`[data-flow-node="${CSS.escape(id)}"]`)?.scrollIntoView({ block: 'nearest', inline: 'nearest' });
	}

	const MOVES: Record<string, 'h' | 'j' | 'k' | 'l'> = {
		h: 'h',
		j: 'j',
		k: 'k',
		l: 'l',
		ArrowLeft: 'h',
		ArrowDown: 'j',
		ArrowUp: 'k',
		ArrowRight: 'l'
	};

	/** Movement keys; true when handled. */
	export function handleKey(event: KeyboardEvent): boolean {
		if (!plain(event)) return false;
		const move = MOVES[event.key];
		if (move && selected) {
			select(step(l, selected, move));
			return true;
		}
		if (event.key === 'g') {
			const root = nodes.keys().next().value;
			if (root) select(root);
			return true;
		}
		return false;
	}
</script>

<div class="bg-muted/20 relative min-h-0 flex-1 overflow-auto rounded-lg border" bind:this={scroller}>
	<div class="relative" style:width="{l.width}px" style:height="{l.height}px">
		<svg class="pointer-events-none absolute inset-0" width={l.width} height={l.height} aria-hidden="true">
			{#each edges as e (`${e.from}>${e.to}`)}
				{@const a = l.placed.get(e.from)}
				{@const b = l.placed.get(e.to)}
				{#if a && b}
					{@const d = edgePath(a, b)}
					{@const lit = selected === e.from || selected === e.to}
					{#if sim}
						{@const p = paths.get(`${e.from}>${e.to}`)?.path ?? 'skipped'}
						<path {d} fill="none" class="{PATH_STROKE[p]} {p === 'skipped' ? 'opacity-30' : 'opacity-25'}" stroke-width={p === 'skipped' ? 1.5 : lit ? 4 : 3} />
						{#if p === 'taken' || p === 'maybe'}
							<path {d} fill="none" class="flow-dash {PATH_STROKE[p]}" stroke-width={lit ? 3 : 2.25} stroke-linecap="round" />
						{:else if p === 'blocked'}
							<path {d} fill="none" class={PATH_STROKE[p]} stroke-width="2" stroke-dasharray="3 4" />
						{/if}
					{:else}
						{@const stroke = e.cross && !e.tone ? CROSS_STROKE : EDGE_STROKE[e.tone ?? 'none']}
						<path {d} fill="none" class="{stroke} opacity-25" stroke-width={lit ? 3 : 2} />
						{#if e.tone !== 'bad' && e.tone !== 'off'}
							<path {d} fill="none" class="flow-dash {stroke}" stroke-width={lit ? 2.5 : 1.75} stroke-linecap="round" />
						{:else}
							<path {d} fill="none" class={stroke} stroke-width="1.5" stroke-dasharray="3 4" />
						{/if}
					{/if}
				{/if}
			{/each}
		</svg>

		{#each edges as e (`label:${e.from}>${e.to}`)}
			{@const b = l.placed.get(e.to)}
			{@const p = paths.get(`${e.from}>${e.to}`)}
			{#if b && e.label}
				<div
					class="text-muted-foreground pointer-events-auto absolute truncate text-right font-mono text-[10px] leading-4 {sim && (!p || p.path === 'skipped') ? 'opacity-40' : ''}"
					style:left="{b.x - COL_GAP + 8}px"
					style:top="{b.y + NODE_H / 2 - 17}px"
					style:width="{COL_GAP - 16}px"
					title={p?.reason ? `${e.label}\n${p.reason}` : e.label}
				>
					<span class="bg-background/80 rounded px-1 {e.tone === 'bad' || p?.path === 'blocked' ? 'text-red-600 dark:text-red-400' : ''}">{e.label}</span>
				</div>
			{/if}
		{/each}

		{#each l.placed.values() as p (p.node.id)}
			{@const n = p.node}
			{@const Icon = ICONS[n.kind] ?? CircleAlert}
			{@const v = reach.get(n.id)}
			<button
				class="bg-card animate-in fade-in zoom-in-95 absolute flex items-center gap-2 rounded-lg border px-2 text-left shadow-xs transition-[left,top,opacity] duration-300 hover:border-ring/60 {selected === n.id ? 'ring-ring border-ring ring-2' : ''} {n.kind === 'note' && !v ? 'border-dashed' : ''} {v ? REACH_NODE[v.reach] : sim ? 'opacity-35' : ''}"
				style:left="{p.x}px"
				style:top="{p.y}px"
				style:width="{NODE_W}px"
				style:height="{NODE_H}px"
				onclick={() => select(n.id)}
				data-flow-node={n.id}
				data-kind={n.kind}
				data-reach={v?.reach}
				title={v?.reason ? `${n.title}\n${REACH_LABEL[v.reach]}: ${v.reason}` : n.title}
			>
				<span class="flex size-7 shrink-0 items-center justify-center rounded-md {KIND_TINT[n.kind] ?? ''}">
					<Icon class="size-4" />
				</span>
				<span class="min-w-0 flex-1">
					<span class="block truncate text-xs font-medium">{n.title}</span>
					{#if v?.reach === 'blocked' && v.reason}
						<span class="block truncate text-[10px] text-red-600 dark:text-red-400">{v.reason}</span>
					{:else if n.subtitle}<span class="text-muted-foreground block truncate text-[10px]">{n.subtitle}</span>{/if}
				</span>
				{#if n.tone}<span class="size-2 shrink-0 rounded-full {TONE_DOT[n.tone]}" title={n.tone}></span>{/if}
				{#if v?.reach === 'blocked'}
					<span class="absolute -top-2 left-2 rounded-full bg-red-500 px-1.5 text-[9px] leading-3.5 font-semibold text-white" data-flow-blocked>blocked</span>
				{/if}
				{#if n.account && l.parent.get(n.id) && nodes.get(l.parent.get(n.id) ?? '')?.account !== n.account}
					<span
						class="absolute -top-2 right-2 max-w-[70%] truncate rounded-full border border-violet-500/40 bg-violet-500/15 px-1.5 text-[9px] leading-3.5 font-medium text-violet-700 backdrop-blur dark:text-violet-300"
						title="Account {n.account}"
						data-flow-account
					>
						{n.account}
					</span>
				{/if}
			</button>
		{/each}
	</div>
</div>

{#if current}
	<div class="mt-2 max-h-40 shrink-0 overflow-auto rounded-lg border px-3 py-2 text-xs" data-flow-details>
		<div class="mb-1 flex items-baseline gap-2 font-medium">
			<span class="min-w-0 truncate">{current.title}</span>
			{#if verdict}
				<span class="shrink-0 {REACH_TEXT[verdict.reach]}" data-flow-verdict>
					{REACH_LABEL[verdict.reach]}{verdict.reason ? `: ${verdict.reason}` : ''}
				</span>
			{/if}
		</div>
		{#if verdict?.checks.length}
			<ul class="mb-1.5 grid gap-0.5 font-mono text-[11px]" data-flow-checks>
				{#each verdict.checks as [what, outcome], i (i)}
					<li class="flex gap-2">
						<span class="text-muted-foreground w-56 shrink-0 truncate font-sans">{what}</span>
						<span
							class="min-w-0 break-all {outcome.startsWith('✗') ? 'text-red-600 dark:text-red-400' : outcome.startsWith('?') ? 'text-amber-600 dark:text-amber-400' : ''}"
						>
							{outcome}
						</span>
					</li>
				{/each}
			</ul>
		{/if}
		<dl class="grid grid-cols-[max-content_minmax(0,1fr)] gap-x-3 gap-y-0.5 sm:grid-cols-[max-content_minmax(0,1fr)_max-content_minmax(0,1fr)]">
			{#each current.facts as [k, v] (k)}
				<dt class="text-muted-foreground">{k}</dt>
				<dd class="min-w-0 break-all select-text">{v}</dd>
			{/each}
		</dl>
	</div>
{/if}

<style>
	.flow-dash {
		stroke-dasharray: 6 8;
		animation: flow 0.9s linear infinite;
	}
	@keyframes flow {
		to {
			stroke-dashoffset: -14;
		}
	}
	@media (prefers-reduced-motion: reduce) {
		.flow-dash {
			animation: none;
		}
	}
</style>
