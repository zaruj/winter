<script lang="ts">
	import Kbd from '#lib/components/Kbd.svelte';
	import { clamp, moveCursor, plain } from '#lib/keys.svelte.js';
	import ExternalLink from '@lucide/svelte/icons/external-link';
	import X from '@lucide/svelte/icons/x';
	import { untrack } from 'svelte';
	import { forwardLabel, forwards, forwardUrl } from './forwards.svelte.js';

	// Every running port forward (`F`): `o` opens it in the browser, `x` stops it.

	let {
		onClose,
		selectLast = false
	}: {
		onClose: () => void;
		/** Start on the newest forward (just started). */
		selectLast?: boolean;
	} = $props();
	let cursor = $state(untrack(() => (selectLast ? forwards.items.length - 1 : 0)));
	let error = $state<string | null>(null);
	const items = $derived(forwards.items);

	$effect(() => {
		cursor = clamp(cursor, items.length);
	});

	async function act(run: () => Promise<void>) {
		try {
			error = null;
			await run();
		} catch (e) {
			error = String(e);
		}
	}

	export function handleKey(event: KeyboardEvent): boolean {
		const next = moveCursor(event, cursor, items.length, true);
		const f = items[cursor];
		if (next !== null) cursor = next;
		else if (event.key === 'Escape' || (plain(event) && event.key === 'F')) onClose();
		else if (plain(event) && (event.key === 'o' || event.key === 'Enter') && f) act(() => forwards.open(f));
		else if (plain(event) && event.key === 'x' && f) act(() => forwards.stop(f.id));
		else if (event.metaKey) return false;
		return true;
	}
</script>

<div class="absolute inset-0 z-30 flex items-start justify-center bg-black/30 p-4 pt-12" role="presentation" onclick={onClose}>
	<div
		class="bg-popover text-popover-foreground w-full max-w-lg rounded-xl border p-2 text-sm shadow-lg"
		role="dialog"
		aria-modal="true"
		aria-label="Port forwards"
		data-port-forwards
		tabindex="-1"
		onclick={(e) => e.stopPropagation()}
		onkeydown={() => {}}
	>
		<h3 class="px-2 pt-1 pb-2 font-semibold">Port forwards</h3>
		{#if !items.length}
			<p class="text-muted-foreground px-2 pb-3 text-xs">None running. Press <Kbd>f</Kbd> on a pod or service to start one.</p>
		{/if}
		<ul class="grid gap-0.5">
			{#each items as f, i (f.id)}
				<li
					class="flex items-center gap-2 rounded-md px-2 py-1 {i === cursor ? 'bg-muted' : ''}"
					data-selected={i === cursor || undefined}
				>
					<button class="min-w-0 flex-1 text-left" onclick={() => (cursor = i)}>
						<span class="font-mono text-xs">localhost:{f.localPort}</span>
						<span class="text-muted-foreground">→</span>
						<span class="truncate">{forwardLabel(f)}</span>
						<span class="text-muted-foreground text-xs">· {f.target.namespace} · {f.context}</span>
					</button>
					<button class="text-muted-foreground hover:text-foreground" title="Open {forwardUrl(f)} (o)" aria-label="Open" onclick={() => act(() => forwards.open(f))}>
						<ExternalLink class="size-3.5" />
					</button>
					<button class="text-muted-foreground hover:text-foreground" title="Stop (x)" aria-label="Stop" onclick={() => act(() => forwards.stop(f.id))}>
						<X class="size-3.5" />
					</button>
				</li>
			{/each}
		</ul>
		{#if error}<p class="text-destructive px-2 pt-2 text-xs">{error}</p>{/if}
		<div class="text-muted-foreground flex gap-3 border-t px-2 pt-2 mt-2 text-xs">
			<span><Kbd>j</Kbd> <Kbd>k</Kbd> move</span>
			<span><Kbd>o</Kbd> open in browser</span>
			<span><Kbd>x</Kbd> stop</span>
			<span class="ml-auto"><Kbd>Esc</Kbd> close</span>
		</div>
	</div>
</div>
