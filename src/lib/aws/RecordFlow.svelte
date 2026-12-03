<script lang="ts">
	import Kbd from '#lib/components/Kbd.svelte';
	import { Button } from '#lib/components/ui/button/index.js';
	import { plain } from '#lib/keys.svelte.js';
	import FlaskConical from '@lucide/svelte/icons/flask-conical';
	import LoaderCircle from '@lucide/svelte/icons/loader-circle';
	import RefreshCw from '@lucide/svelte/icons/refresh-cw';
	import Waypoints from '@lucide/svelte/icons/waypoints';
	import X from '@lucide/svelte/icons/x';
	import { traceRecord, type DnsRecord, type FlowEdge, type FlowNode, type Simulation } from './api.js';
	import { merge } from './flow.js';
	import FlowGraph from './FlowGraph.svelte';
	import SimulateBar from './SimulateBar.svelte';

	// Where a Route 53 record leads, drawn as it is traced: record → load balancer → listener →
	// target group → targets, following aliases, CNAMEs and load balancers behind load balancers.
	// Keys: h j k l (or arrows) move between nodes, s simulates traffic, r traces again, Esc
	// closes.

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
	let sim = $state<Simulation | null>(null);
	let graph: FlowGraph | undefined = $state();
	let simulator: SimulateBar | undefined = $state();

	const unhealthy = $derived(edges.filter((e) => e.tone === 'bad').length);
	const accounts = $derived(new Set([...nodes.values()].map((n) => n.account)).size);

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

	/** Shows a simulation and selects where it first stops. */
	function showSim(s: Simulation | null) {
		sim = s;
		const stop = s?.nodes.find((v) => v.reach === 'blocked');
		if (stop) graph?.select(stop.id);
	}

	/** Called by the page before its own keys. */
	export function handleKey(event: KeyboardEvent): boolean {
		if (graph?.handleKey(event)) return true;
		if (!plain(event)) return false;
		if (event.key === 's') {
			simulator?.open();
			return true;
		}
		if (event.key === 'r') {
			trace();
			return true;
		}
		if (event.key === 'Escape') {
			if (simulator?.active()) simulator.close();
			else onClose();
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
		<Button variant="outline" size="sm" onclick={() => simulator?.open()} title="Simulate traffic (s)">
			<FlaskConical />Simulate
		</Button>
		<Button variant="ghost" size="icon-sm" onclick={trace} aria-label="Trace again" title="Trace again (r)">
			<RefreshCw class={done ? '' : 'animate-spin'} />
		</Button>
		<Button variant="ghost" size="icon-sm" onclick={onClose} aria-label="Close flow" title="Back to records (Esc)">
			<X />
		</Button>
	</div>

	<SimulateBar bind:this={simulator} {nodes} {edges} ready={done} onResult={showSim} />

	<FlowGraph bind:this={graph} {nodes} {edges} {sim} bind:selected />

	<div class="text-muted-foreground flex flex-wrap gap-x-4 gap-y-1 pt-2 text-xs">
		<span><Kbd>h</Kbd> <Kbd>j</Kbd> <Kbd>k</Kbd> <Kbd>l</Kbd> move</span>
		<span><Kbd>g</Kbd> record</span>
		<span><Kbd>s</Kbd> simulate</span>
		<span><Kbd>r</Kbd> trace again</span>
		{#if !sim}
			<span class="inline-flex items-center gap-1"><span class="h-0.5 w-4 rounded bg-emerald-500"></span>healthy</span>
			<span class="inline-flex items-center gap-1"><span class="h-0.5 w-4 rounded bg-red-500"></span>unhealthy</span>
			<span class="inline-flex items-center gap-1"><span class="h-0.5 w-4 rounded bg-violet-500"></span>another account</span>
		{/if}
		<span class="ml-auto"><Kbd>Esc</Kbd> {simulator?.active() ? 'close simulation' : 'back to records'}</span>
	</div>
</div>
