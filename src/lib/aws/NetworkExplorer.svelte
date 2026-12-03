<script lang="ts" module>
	import type { NetItem } from './api.js';

	interface Index {
		items: NetItem[];
		/** `[profile, account ID]` of each account searched. */
		accounts: [string, string][];
		skipped: [string, string][];
		done: boolean;
		error: string | null;
	}

	/** Search indexes by profile and region, kept while the app runs; `r` reloads. */
	const cache = new Map<string, Index>();
</script>

<script lang="ts">
	import Kbd from '#lib/components/Kbd.svelte';
	import { Input } from '#lib/components/ui/input/index.js';
	import { moveCursor, plain, scrollToSelected } from '#lib/keys.svelte.js';
	import LoaderCircle from '@lucide/svelte/icons/loader-circle';
	import Search from '@lucide/svelte/icons/search';
	import { tick, untrack } from 'svelte';
	import { searchNetwork } from './api.js';
	import { itemKey, KIND_LABEL, KIND_TINT, search } from './network.js';
	import NetworkFlow from './NetworkFlow.svelte';

	// Network explorer: search the VPCs, subnets, security groups, load balancers, target groups
	// and gateways of every account (one profile per account) in this region, then Enter to draw
	// where a result leads and simulate traffic through it.

	let { profile, region }: { profile: string; region: string } = $props();

	const key = $derived(`${profile}|${region}`);
	let index = $state.raw<Index>({ items: [], accounts: [], skipped: [], done: false, error: null });
	let query = $state('');
	let cursor = $state(0);
	let open = $state<NetItem | null>(null);
	let field: HTMLInputElement | null = $state(null);
	let list: HTMLElement | undefined = $state();
	let flow: NetworkFlow | undefined = $state();

	const results = $derived(search(index.items, query));

	let generation = 0;
	/** Lists everything again in every account. */
	export async function reload() {
		const mine = ++generation;
		const k = key;
		const set = (next: Index) => {
			index = next;
			cache.set(k, next);
		};
		set({ items: [], accounts: [], skipped: [], done: false, error: null });
		try {
			await searchNetwork(profile, region, (u) => {
				if (mine !== generation) return;
				set({
					...index,
					items: u.items.length ? [...index.items, ...u.items] : index.items,
					accounts: u.accounts ?? index.accounts,
					skipped: u.skipped ?? index.skipped,
					done: index.done || u.done
				});
			});
		} catch (e) {
			if (mine === generation) set({ ...index, error: String(e) });
		} finally {
			if (mine === generation && !index.done) set({ ...index, done: true });
		}
	}

	$effect(() => {
		key;
		untrack(() => {
			open = null;
			const known = cache.get(key);
			// A search left half done (the page was left) starts again.
			if (known?.done) {
				generation++;
				index = known;
			} else reload();
		});
	});

	$effect(() => {
		query;
		untrack(() => (cursor = 0));
	});

	$effect(() => {
		if (!open) tick().then(() => field?.focus());
	});

	async function move(to: number) {
		cursor = to;
		await tick();
		scrollToSelected(list);
	}

	function openItem(item: NetItem | undefined) {
		if (item) open = item;
	}

	function onSearchKey(event: KeyboardEvent) {
		const next = moveCursor(event, cursor, results.length, false);
		if (next !== null) move(next);
		else if (event.key === 'Enter') openItem(results[cursor]);
		else if (event.key === 'Escape') {
			if (query) query = '';
			else field?.blur();
		} else return;
		event.preventDefault();
		event.stopPropagation();
	}

	/** Called by the page before its own keys (not while typing in the search). */
	export function handleKey(event: KeyboardEvent): boolean {
		if (open) return flow?.handleKey(event) ?? false;
		const next = moveCursor(event, cursor, results.length, true);
		if (next !== null) {
			move(next);
			return true;
		}
		if (!plain(event)) return false;
		switch (event.key) {
			case 'Enter':
				openItem(results[cursor]);
				return true;
			case '/':
				field?.focus();
				return true;
			case 'r':
				reload();
				return true;
		}
		return false;
	}
</script>

{#if open}
	<NetworkFlow bind:this={flow} item={open} onClose={() => (open = null)} />
{:else}
	<div class="flex h-full min-h-0 flex-col" data-network-explorer>
		<div class="relative pb-2">
			<Search class="text-muted-foreground absolute top-[calc(50%-4px)] left-3 size-4 -translate-y-1/2" />
			<Input
				class="h-10 pl-9 text-base"
				placeholder="Search VPCs, subnets, security groups, ALBs, NLBs, target groups, gateways… (name, ID, CIDR, DNS, account)"
				bind:value={query}
				bind:ref={field}
				onkeydown={onSearchKey}
				data-network-search
			/>
		</div>
		<div class="text-muted-foreground flex flex-wrap items-center gap-x-2 gap-y-0.5 pb-2 text-xs" data-network-status>
			{#if !index.done}<LoaderCircle class="size-3 animate-spin" />{/if}
			<span>
				{#if query}{results.length >= 300 ? '300+' : results.length} of {/if}{index.items.length} resources
				in {index.accounts.length || '…'} account{index.accounts.length === 1 ? '' : 's'} · {region}
			</span>
			{#if index.accounts.length}
				<span class="truncate" title={index.accounts.map(([p, a]) => `${p}: ${a}`).join('\n')}>
					({index.accounts.map(([p]) => p).join(', ')})
				</span>
			{/if}
			{#if index.skipped.length}
				<span class="text-amber-600 dark:text-amber-400" title={index.skipped.map(([p, why]) => `${p}: ${why}`).join('\n')}>
					· not read: {[...new Set(index.skipped.map(([p]) => p))].join(', ')}
				</span>
			{/if}
			{#if index.error}<span class="text-destructive">{index.error}</span>{/if}
		</div>
		<div class="min-h-0 flex-1 overflow-auto rounded-lg border" bind:this={list} role="listbox" aria-label="Search results">
			{#each results as item, i (itemKey(item))}
				<button
					class="hover:bg-muted/60 flex w-full items-center gap-3 border-b px-3 py-1.5 text-left last:border-b-0 {i === cursor ? 'bg-muted shadow-[inset_2px_0_0_var(--foreground)]' : ''}"
					data-selected={i === cursor ? '' : undefined}
					role="option"
					aria-selected={i === cursor}
					onclick={() => (cursor = i)}
					ondblclick={() => openItem(item)}
					data-network-item={item.kind}
				>
					<span class="w-12 shrink-0 rounded px-1.5 py-0.5 text-center text-[10px] font-semibold uppercase {KIND_TINT[item.kind]}">
						{KIND_LABEL[item.kind]}
					</span>
					<span class="min-w-0 flex-1">
						<span class="block truncate text-sm">
							<span class="font-medium">{item.name}</span>
							{#if item.name !== item.id}<span class="text-muted-foreground ml-2 text-xs">{item.id.length > 60 ? `…${item.id.slice(-48)}` : item.id}</span>{/if}
						</span>
						<span class="text-muted-foreground block truncate text-xs">{item.detail}{item.vpc && item.kind !== 'vpc' ? ` · ${item.vpc}` : ''}</span>
					</span>
					<span class="hidden shrink-0 text-right text-xs sm:block">
						<span class="block font-medium">{item.profile}</span>
						<span class="text-muted-foreground block tabular-nums">{item.account}</span>
					</span>
				</button>
			{:else}
				<div class="text-muted-foreground p-6 text-center text-sm">
					{#if !index.done}Searching every account…{:else if query}Nothing matches “{query}”.{:else}Nothing found.{/if}
				</div>
			{/each}
		</div>
		<div class="text-muted-foreground flex flex-wrap gap-x-4 gap-y-1 pt-2 text-xs">
			<span><Kbd>↑</Kbd> <Kbd>↓</Kbd> move</span>
			<span><Kbd>Enter</Kbd> graph</span>
			<span><Kbd>/</Kbd> search</span>
			<span><Kbd>r</Kbd> search the accounts again</span>
		</div>
	</div>
{/if}
