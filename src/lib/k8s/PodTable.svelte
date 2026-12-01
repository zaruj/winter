<script lang="ts" module>
	/** A pod's CPU (millicores) and memory (bytes) in use; null when unknown. */
	export interface Usage {
		cpuMillis: number | null;
		memoryBytes: number | null;
	}
</script>

<script lang="ts">
	import { Button } from '#lib/components/ui/button/index.js';
	import ScrollText from '@lucide/svelte/icons/scroll-text';
	import SquareTerminal from '@lucide/svelte/icons/square-terminal';
	import type { PodSummary } from './api.js';
	import { age, bytes, cpu, healthDot, podHealth } from './format.js';
	import { openLogs, openShell } from './pod-actions.js';
	import { itemKey } from './resource-list.svelte.js';
	import ResourceTable, { type Column } from './ResourceTable.svelte';

	// Pods as `kubectl get pods` shows them, with Logs and Shell buttons on each row.
	let {
		context,
		list,
		rows,
		cursor = $bindable(0),
		now,
		showNamespace = true,
		showNode = true,
		compact = false,
		usage = null
	}: {
		context: string;
		list: { loading: boolean; error: string | null; items: readonly unknown[] };
		rows: PodSummary[];
		cursor?: number;
		/** Current time for the Age column, ticking in the parent. */
		now: number;
		showNamespace?: boolean;
		showNode?: boolean;
		/** For a narrow panel: namespace under the name, fewer columns. */
		compact?: boolean;
		/** CPU and memory in use, by `namespace/name`; null hides the columns (no metrics). */
		usage?: Map<string, Usage> | null;
	} = $props();

	const usageOf = (p: PodSummary) => usage?.get(itemKey(p));
	// In a narrow panel they give way first, so the name keeps its room.
	const usageColumns = $derived<Column<PodSummary>[]>(
		usage
			? [
					{ header: 'CPU', class: 'w-14 text-right tabular-nums', hide: compact ? 'sm' : undefined, cell: podCpu },
					{ header: 'Memory', class: 'w-16 text-right tabular-nums', hide: compact ? 'sm' : undefined, cell: podMemory }
				]
			: []
	);

	/** Measured by the table; the Namespace column shows from its `xl` width. */
	let width = $state(0);
	const namespaceColumn = $derived(width >= 1100);

	const columns = $derived<Column<PodSummary>[]>(compact ? [
		{ header: 'Name', class: 'truncate', cell: podNameWithNamespace },
		{ header: 'Ready', class: 'w-11', text: (p) => `${p.ready}/${p.containers}` },
		{ header: 'Status', class: 'w-28 truncate', cell: podStatus },
		...usageColumns,
		{ header: ' ', class: 'w-16 text-right', cell: podActions }
	] : [
		// Fixed widths: the name takes what is left and is cut short, so the table never scrolls
		// sideways. When the Namespace column does not fit, the namespace prefixes the name.
		...(showNamespace
			? [{ header: 'Namespace', class: 'w-36 truncate text-muted-foreground', hide: 'xl', text: (p) => p.namespace } as Column<PodSummary>]
			: []),
		{ header: 'Name', class: 'truncate', cell: podName },
		{ header: 'Ready', class: 'w-14', text: (p) => `${p.ready}/${p.containers}` },
		{ header: 'Status', class: 'w-28 truncate', cell: podStatus },
		...usageColumns,
		{ header: 'Restarts', class: 'w-20', hide: 'sm', cell: podRestarts },
		{ header: 'IP', class: 'w-28 truncate text-muted-foreground tabular-nums', hide: 'md', text: (p) => p.ip ?? '-' },
		...(showNode
			? [{ header: 'Node', class: 'w-40 truncate text-muted-foreground', hide: 'xl', text: (p) => p.node ?? '-' } as Column<PodSummary>]
			: []),
		{ header: 'Age', class: 'w-14 text-muted-foreground text-right', hide: 'sm', text: (p) => age(p.created, now) },
		{ header: ' ', class: 'w-16 text-right', cell: podActions }
	]);
</script>

{#snippet podName(p: PodSummary)}
	<div class="truncate font-medium" title="{p.namespace}/{p.name}">
		{#if showNamespace && !namespaceColumn}<span class="text-muted-foreground font-normal">{p.namespace}/</span>{/if}{p.name}
	</div>
{/snippet}

{#snippet podNameWithNamespace(p: PodSummary)}
	<div class="truncate" title="{p.namespace}/{p.name}">
		<span class="text-muted-foreground">{p.namespace}/</span><span class="font-medium">{p.name}</span>
	</div>
{/snippet}

{#snippet podStatus(p: PodSummary)}
	<span class="inline-flex items-center gap-2">
		<span class="size-2 shrink-0 rounded-full {healthDot[podHealth(p.status)]}"></span>
		{p.status}
	</span>
{/snippet}

{#snippet podCpu(p: PodSummary)}
	{@const u = usageOf(p)}
	<span class={u?.cpuMillis == null ? 'text-muted-foreground' : ''}>{u?.cpuMillis == null ? '-' : u.cpuMillis < 0.5 ? '0m' : cpu(Math.round(u.cpuMillis))}</span>
{/snippet}

{#snippet podMemory(p: PodSummary)}
	{@const u = usageOf(p)}
	<span class={u?.memoryBytes == null ? 'text-muted-foreground' : ''}>{bytes(u?.memoryBytes)}</span>
{/snippet}

{#snippet podRestarts(p: PodSummary)}
	<span class={p.restarts > 0 ? 'text-amber-600 dark:text-amber-400' : ''}>{p.restarts}</span>
{/snippet}

{#snippet podActions(p: PodSummary)}
	<span class="inline-flex gap-0.5">
		<Button variant="ghost" size="icon-xs" title="Logs (l)" aria-label="Logs" onclick={() => openLogs(context, p)}>
			<ScrollText />
		</Button>
		<Button variant="ghost" size="icon-xs" title="Shell (s)" aria-label="Shell" onclick={() => openShell(context, p)}>
			<SquareTerminal />
		</Button>
	</span>
{/snippet}

<ResourceTable
	{list}
	{rows}
	{columns}
	key={itemKey}
	bind:cursor
	onActivate={(p) => openLogs(context, p)}
	fixed
	bind:width
/>
