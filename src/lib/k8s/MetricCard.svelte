<script lang="ts">
	import type { Component } from 'svelte';

	// One live figure of a node: label, a big value, what it is out of, and a bar when it is a share.

	let {
		icon: Icon,
		label,
		value,
		sub,
		percent = null,
		note = null
	}: {
		icon: Component;
		label: string;
		value: string;
		sub: string;
		/** Share used, 0-100; draws the bar. */
		percent?: number | null;
		/** A small extra line, e.g. pressure or what is free. */
		note?: string | null;
	} = $props();

	const tone = $derived(
		percent === null ? '' : percent >= 90 ? 'bg-red-500' : percent >= 70 ? 'bg-amber-500' : 'bg-emerald-500'
	);
</script>

<div class="bg-card flex min-w-0 flex-col gap-1 rounded-lg border p-2.5" data-metric={label}>
	<div class="text-muted-foreground flex items-center gap-1.5 text-[11px] font-medium tracking-wide uppercase">
		<Icon class="size-3.5" />
		<span class="flex-1 truncate">{label}</span>
		{#if percent !== null}<span class="text-foreground tabular-nums">{Math.round(percent)}%</span>{/if}
	</div>
	<div class="truncate text-lg leading-tight font-semibold tabular-nums" title={value}>{value}</div>
	<div class="text-muted-foreground truncate text-xs tabular-nums" title={sub}>{sub}</div>
	{#if percent !== null}
		<div class="bg-muted h-1.5 overflow-hidden rounded-full">
			<div class="h-full rounded-full transition-[width] duration-500 {tone}" style="width: {Math.min(percent, 100)}%"></div>
		</div>
	{/if}
	{#if note}<div class="text-muted-foreground truncate text-[11px]" title={note}>{note}</div>{/if}
</div>
