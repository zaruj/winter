<script lang="ts">
	import Kbd from '#lib/components/Kbd.svelte';
	import { Button } from '#lib/components/ui/button/index.js';
	import { plain } from '#lib/keys.svelte.js';
	import CircleAlert from '@lucide/svelte/icons/circle-alert';
	import Cloud from '@lucide/svelte/icons/cloud';
	import CornerUpRight from '@lucide/svelte/icons/corner-up-right';
	import EthernetPort from '@lucide/svelte/icons/ethernet-port';
	import Globe from '@lucide/svelte/icons/globe';
	import Layers from '@lucide/svelte/icons/layers';
	import LoaderCircle from '@lucide/svelte/icons/loader-circle';
	import MapPin from '@lucide/svelte/icons/map-pin';
	import Network from '@lucide/svelte/icons/network';
	import Plug from '@lucide/svelte/icons/plug';
	import RefreshCw from '@lucide/svelte/icons/refresh-cw';
	import Server from '@lucide/svelte/icons/server';
	import Waypoints from '@lucide/svelte/icons/waypoints';
	import X from '@lucide/svelte/icons/x';
	import Zap from '@lucide/svelte/icons/zap';
	import { tick, type Component } from 'svelte';
	import { traceRecord, type DnsRecord, type FlowEdge, type FlowKind, type FlowNode, type FlowTone } from './api.js';
	import { COL_GAP, edgePath, layout, merge, NODE_H, NODE_W, step } from './flow.js';
	import { TONE_DOT } from './tone.js';

	// Where a Route 53 record leads, drawn as it is traced: record → load balancer → listener →
	// target group → targets, following aliases, CNAMEs and load balancers behind load balancers.
	// Keys: h j k l (or arrows) move between nodes, r traces again, Esc closes.

	let {
		profile,
		region,
		zoneId,
		record,
		onClose
	}: {
		profile: string;
		/** Where plain addresses are looked up. */
		region: string;
		zoneId: string;
		record: DnsRecord;
		onClose: () => void;
	} = $props();

	let nodes = $state.raw(new Map<string, FlowNode>());
	let edges = $state.raw<FlowEdge[]>([]);
	let done = $state(false);
	let error = $state<string | null>(null);
	/** Profiles whose accounts could not be searched, with why. */
	let skipped = $state<[string, string][]>([]);
	let selected = $state<string | null>(null);
	let scroller: HTMLElement | undefined = $state();

	const l = $derived(layout(nodes, edges));
	const current = $derived(selected ? nodes.get(selected) : undefined);
	const unhealthy = $derived(edges.filter((e) => e.tone === 'bad').length);
	const accounts = $derived(new Set([...nodes.values()].map((n) => n.account)).size);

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
		note: CircleAlert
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
		note: 'text-amber-600 dark:text-amber-400 bg-amber-500/10'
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

	let generation = 0;
	export async function trace() {
		const mine = ++generation;
		nodes = new Map();
		edges = [];
		skipped = [];
		done = false;
		error = null;
		try {
			await traceRecord(profile, region, zoneId, record, (update) => {
				if (mine !== generation) return;
				({ nodes, edges } = merge(nodes, edges, update));
				if (update.skipped) skipped = update.skipped;
				if (update.done) done = true;
				if (!selected || !nodes.has(selected)) selected = nodes.keys().next().value ?? null;
			});
		} catch (e) {
			if (mine === generation) error = String(e);
		} finally {
			if (mine === generation) done = true;
		}
	}

	$effect(() => {
		record;
		trace();
	});

	async function select(id: string) {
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

	/** Called by the page before its own keys. */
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
		if (event.key === 'r') {
			trace();
			return true;
		}
		if (event.key === 'Escape') {
			onClose();
			return true;
		}
		return false;
	}
</script>

<div class="flex h-full min-h-0 flex-col" data-record-flow>
	<div class="flex items-center gap-2 pb-2">
		<Waypoints class="text-muted-foreground size-4 shrink-0" />
		<div class="min-w-0 flex-1">
			<div class="truncate text-sm font-medium">
				{record.name} <span class="text-muted-foreground font-normal">{record.type}{record.setIdentifier ? ` · ${record.setIdentifier}` : ''}</span>
			</div>
			<div class="text-muted-foreground flex items-center gap-1.5 text-xs" data-flow-status>
				{#if !done}
					<LoaderCircle class="size-3 animate-spin" />Following… {nodes.size} found
				{:else if error}
					<span class="text-destructive">{error}</span>
				{:else}
					{nodes.size} resource{nodes.size === 1 ? '' : 's'}
					{#if accounts > 1}<span class="text-violet-600 dark:text-violet-400">· {accounts} accounts</span>{/if}
					{#if unhealthy}<span class="text-red-600 dark:text-red-400">· {unhealthy} unhealthy target{unhealthy === 1 ? '' : 's'}</span>{/if}
				{/if}
				{#if skipped.length}
					<span
						class="text-amber-600 dark:text-amber-400"
						title={skipped.map(([p, why]) => `${p}: ${why}`).join('\n')}
						data-flow-skipped
					>
						· not searched: {skipped.map(([p]) => p).join(', ')}
					</span>
				{/if}
			</div>
		</div>
		<Button variant="ghost" size="icon-sm" onclick={trace} aria-label="Trace again" title="Trace again (r)">
			<RefreshCw class={done ? '' : 'animate-spin'} />
		</Button>
		<Button variant="ghost" size="icon-sm" onclick={onClose} aria-label="Close flow" title="Back to records (Esc)">
			<X />
		</Button>
	</div>

	<div class="bg-muted/20 relative min-h-0 flex-1 overflow-auto rounded-lg border" bind:this={scroller}>
		<div class="relative" style:width="{l.width}px" style:height="{l.height}px">
			<svg class="pointer-events-none absolute inset-0" width={l.width} height={l.height} aria-hidden="true">
				{#each edges as e (`${e.from}>${e.to}`)}
					{@const a = l.placed.get(e.from)}
					{@const b = l.placed.get(e.to)}
					{#if a && b}
						{@const d = edgePath(a, b)}
						{@const stroke = e.cross && !e.tone ? CROSS_STROKE : EDGE_STROKE[e.tone ?? 'none']}
						{@const lit = selected === e.from || selected === e.to}
						<path {d} fill="none" class="{stroke} opacity-25" stroke-width={lit ? 3 : 2} />
						{#if e.tone !== 'bad' && e.tone !== 'off'}
							<path {d} fill="none" class="flow-dash {stroke}" stroke-width={lit ? 2.5 : 1.75} stroke-linecap="round" />
						{:else}
							<path {d} fill="none" class={stroke} stroke-width="1.5" stroke-dasharray="3 4" />
						{/if}
					{/if}
				{/each}
			</svg>

			{#each edges as e (`label:${e.from}>${e.to}`)}
				{@const b = l.placed.get(e.to)}
				{#if b && e.label}
					<div
						class="text-muted-foreground pointer-events-auto absolute truncate text-right font-mono text-[10px] leading-4"
						style:left="{b.x - COL_GAP + 8}px"
						style:top="{b.y + NODE_H / 2 - 17}px"
						style:width="{COL_GAP - 16}px"
						title={e.label}
					>
						<span class="bg-background/80 rounded px-1 {e.tone === 'bad' ? 'text-red-600 dark:text-red-400' : ''}">{e.label}</span>
					</div>
				{/if}
			{/each}

			{#each l.placed.values() as p (p.node.id)}
				{@const n = p.node}
				{@const Icon = ICONS[n.kind]}
				<button
					class="bg-card animate-in fade-in zoom-in-95 absolute flex items-center gap-2 rounded-lg border px-2 text-left shadow-xs transition-[left,top] duration-300 hover:border-ring/60 {selected === n.id ? 'ring-ring border-ring ring-2' : ''} {n.kind === 'note' ? 'border-dashed' : ''}"
					style:left="{p.x}px"
					style:top="{p.y}px"
					style:width="{NODE_W}px"
					style:height="{NODE_H}px"
					onclick={() => select(n.id)}
					data-flow-node={n.id}
					data-kind={n.kind}
					title={n.title}
				>
					<span class="flex size-7 shrink-0 items-center justify-center rounded-md {KIND_TINT[n.kind]}">
						<Icon class="size-4" />
					</span>
					<span class="min-w-0 flex-1">
						<span class="block truncate text-xs font-medium">{n.title}</span>
						{#if n.subtitle}<span class="text-muted-foreground block truncate text-[10px]">{n.subtitle}</span>{/if}
					</span>
					{#if n.tone}<span class="size-2 shrink-0 rounded-full {TONE_DOT[n.tone]}" title={n.tone}></span>{/if}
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
		<div class="mt-2 max-h-32 shrink-0 overflow-auto rounded-lg border px-3 py-2 text-xs" data-flow-details>
			<div class="mb-1 font-medium">{current.title}</div>
			<dl class="grid grid-cols-[max-content_minmax(0,1fr)] gap-x-3 gap-y-0.5 sm:grid-cols-[max-content_minmax(0,1fr)_max-content_minmax(0,1fr)]">
				{#each current.facts as [k, v] (k)}
					<dt class="text-muted-foreground">{k}</dt>
					<dd class="min-w-0 break-all select-text">{v}</dd>
				{/each}
			</dl>
		</div>
	{/if}

	<div class="text-muted-foreground flex flex-wrap gap-x-4 gap-y-1 pt-2 text-xs">
		<span><Kbd>h</Kbd> <Kbd>j</Kbd> <Kbd>k</Kbd> <Kbd>l</Kbd> move</span>
		<span><Kbd>g</Kbd> record</span>
		<span><Kbd>r</Kbd> trace again</span>
		<span class="inline-flex items-center gap-1"><span class="h-0.5 w-4 rounded bg-emerald-500"></span>healthy</span>
		<span class="inline-flex items-center gap-1"><span class="h-0.5 w-4 rounded bg-red-500"></span>unhealthy</span>
		<span class="inline-flex items-center gap-1"><span class="h-0.5 w-4 rounded bg-violet-500"></span>another account</span>
		<span class="ml-auto"><Kbd>Esc</Kbd> back to records</span>
	</div>
</div>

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
