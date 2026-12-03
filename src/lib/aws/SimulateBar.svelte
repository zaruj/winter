<script lang="ts" module>
	/** The last packet sent, kept while the app runs so the next graph starts with it. */
	const last = $state({ source: '', port: '', host: '', path: '' });
</script>

<script lang="ts">
	import { Button } from '#lib/components/ui/button/index.js';
	import { Input } from '#lib/components/ui/input/index.js';
	import Kbd from '#lib/components/Kbd.svelte';
	import FlaskConical from '@lucide/svelte/icons/flask-conical';
	import LoaderCircle from '@lucide/svelte/icons/loader-circle';
	import Play from '@lucide/svelte/icons/play';
	import X from '@lucide/svelte/icons/x';
	import { tick, untrack } from 'svelte';
	import { simulate, type FlowEdge, type FlowNode, type Simulation } from './api.js';

	// Simulate traffic through the graph: a source address (and optionally a port, host and
	// path), checked hop by hop against security groups, network ACLs, schemes, listener rules
	// and target health. `s` opens it; Enter runs; Esc closes.

	let {
		nodes,
		edges,
		/** The graph is complete. */
		ready,
		onResult
	}: {
		nodes: Map<string, FlowNode>;
		edges: FlowEdge[];
		ready: boolean;
		onResult: (sim: Simulation | null) => void;
	} = $props();

	let shown = $state(false);
	let running = $state(false);
	let error = $state<string | null>(null);
	let result = $state<Simulation | null>(null);
	let field: HTMLInputElement | null = $state(null);

	export async function open() {
		shown = true;
		await tick();
		field?.focus();
		field?.select();
	}

	export function close() {
		shown = false;
		clear();
	}

	export function clear() {
		result = null;
		error = null;
		onResult(null);
	}

	/** Whether there is something to close with Esc. */
	export function active() {
		return shown || result !== null;
	}

	let generation = 0;
	export async function run() {
		if (!ready) {
			error = 'Wait for the graph to finish';
			return;
		}
		const source = last.source.trim();
		if (!source) {
			error = 'Enter the source IP address';
			field?.focus();
			return;
		}
		const port = last.port.trim() ? Number(last.port.trim()) : null;
		if (port !== null && (!Number.isInteger(port) || port < 1 || port > 65535)) {
			error = 'Port must be 1–65535';
			return;
		}
		const mine = ++generation;
		running = true;
		error = null;
		try {
			const sim = await simulate([...nodes.values()], edges, {
				source,
				port,
				host: last.host.trim() || null,
				path: last.path.trim() || null
			});
			if (mine !== generation) return;
			result = sim;
			onResult(sim);
		} catch (e) {
			if (mine === generation) error = String(e);
		} finally {
			if (mine === generation) running = false;
		}
	}

	// The graph changed (traced again): the old answer no longer fits.
	$effect(() => {
		nodes;
		edges;
		untrack(() => {
			if (result) clear();
		});
	});

	function onkeydown(event: KeyboardEvent) {
		if (event.key === 'Enter') run();
		else if (event.key === 'Escape') (event.currentTarget as HTMLElement).blur();
		else return;
		event.preventDefault();
		event.stopPropagation();
	}
</script>

{#if shown}
	<div class="mb-2 rounded-lg border px-2 py-1.5" data-simulate>
		<div class="flex flex-wrap items-center gap-2">
			<FlaskConical class="text-muted-foreground size-4 shrink-0" />
			<span class="text-sm font-medium">Simulate</span>
			<Input
				class="h-7 w-40 font-mono text-xs"
				placeholder="Source IP (203.0.113.5)"
				bind:value={last.source}
				bind:ref={field}
				{onkeydown}
				aria-label="Source IP"
				data-simulate-source
			/>
			<Input
				class="h-7 w-20 font-mono text-xs"
				placeholder="Port"
				inputmode="numeric"
				bind:value={last.port}
				{onkeydown}
				aria-label="Port (every listener when empty)"
				title="Port at the entry; every listener when empty"
			/>
			<Input
				class="h-7 w-44 font-mono text-xs"
				placeholder="Host (optional)"
				bind:value={last.host}
				{onkeydown}
				aria-label="Host header"
				title="For listener rules that test the host"
			/>
			<Input
				class="h-7 w-36 font-mono text-xs"
				placeholder="Path (optional)"
				bind:value={last.path}
				{onkeydown}
				aria-label="Path"
				title="For listener rules that test the path"
			/>
			<Button size="sm" class="h-7" onclick={run} disabled={running || !ready} title={ready ? 'Run (Enter)' : 'Wait for the graph to finish'}>
				{#if running}<LoaderCircle class="animate-spin" />{:else}<Play />{/if}
				Run
			</Button>
			<Button variant="ghost" size="icon-sm" onclick={close} aria-label="Close simulation" title="Close (Esc)">
				<X />
			</Button>
		</div>
		{#if error}
			<div class="text-destructive mt-1 text-xs">{error}</div>
		{:else if result}
			<div class="mt-1 flex flex-wrap items-center gap-x-3 gap-y-0.5 text-xs" data-simulate-result>
				<span class="font-medium {result.blocked && !result.reached ? 'text-red-600 dark:text-red-400' : result.reached ? 'text-emerald-600 dark:text-emerald-400' : 'text-amber-600 dark:text-amber-400'}">
					{result.summary}
				</span>
				<span class="text-muted-foreground inline-flex items-center gap-1"><span class="h-0.5 w-4 rounded bg-emerald-500"></span>taken</span>
				<span class="text-muted-foreground inline-flex items-center gap-1"><span class="h-0.5 w-4 rounded bg-amber-500"></span>maybe (needs host, path, …)</span>
				<span class="text-muted-foreground inline-flex items-center gap-1"><span class="h-0.5 w-4 rounded bg-red-500"></span>blocked</span>
				{#if result.errors.length}
					<span class="text-amber-600 dark:text-amber-400" title={result.errors.join('\n')}>· {result.errors.length} rule set{result.errors.length === 1 ? '' : 's'} not readable</span>
				{/if}
				<button class="text-muted-foreground hover:text-foreground ml-auto underline-offset-2 hover:underline" onclick={clear}>clear</button>
			</div>
		{:else}
			<div class="text-muted-foreground mt-1 text-xs">
				Checks security groups, network ACLs, load balancer scheme, listener ports and rules, and target health along the path. <Kbd>Enter</Kbd> run
			</div>
		{/if}
	</div>
{/if}
