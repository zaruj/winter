<script lang="ts">
	import Kbd from '#lib/components/Kbd.svelte';
	import { Button } from '#lib/components/ui/button/index.js';
	import { moveCursor } from '#lib/keys.svelte.js';
	import type { ForwardTarget, PortForward } from './api.js';
	import { forwards, suggestLocal } from './forwards.svelte.js';

	// Starts a port forward (`f` on a pod or service): pick the port, edit the local port, Enter.
	// The page passes every key in through `handleKey` while this is open; digits go to the field.

	let {
		context,
		target,
		ports,
		onStarted,
		onClose
	}: {
		context: string;
		target: Omit<ForwardTarget, 'port'>;
		/** Ports to choose from; empty when none are declared (then typed in). */
		ports: number[];
		onStarted: (forward: PortForward) => void;
		onClose: () => void;
	} = $props();

	let cursor = $state(0);
	let remoteText = $state('');
	let localText = $state('');
	/** The local port was typed, so it no longer follows the chosen port. */
	let edited = $state(false);
	let error = $state<string | null>(null);
	let busy = $state(false);
	let localField: HTMLInputElement | undefined = $state();
	let remoteField: HTMLInputElement | undefined = $state();

	const remote = $derived(ports.length ? ports[cursor] : Number(remoteText));
	const local = $derived(localText.trim() === '' ? null : Number(localText));
	const valid = (n: number | null) => n === null || (Number.isInteger(n) && n > 0 && n < 65536);

	$effect(() => {
		if (!edited && remote > 0) localText = String(suggestLocal(remote));
	});
	$effect(() => {
		(ports.length ? localField : remoteField)?.focus();
	});

	async function start() {
		if (busy) return;
		if (!(remote > 0 && remote < 65536) || !valid(local)) {
			error = 'Ports are numbers from 1 to 65535.';
			return;
		}
		busy = true;
		error = null;
		try {
			onStarted(await forwards.start(context, { ...target, port: remote }, local));
		} catch (e) {
			error = String(e);
		} finally {
			busy = false;
		}
	}

	export function handleKey(event: KeyboardEvent): boolean {
		if (event.key === 'Escape') onClose();
		else if (event.key === 'Enter') start();
		else {
			const next = moveCursor(event, cursor, ports.length, false);
			if (next === null) return false;
			cursor = next;
		}
		return true;
	}
</script>

<div class="absolute inset-0 z-30 flex items-start justify-center bg-black/30 p-4 pt-12" role="presentation" onclick={onClose}>
	<div
		class="bg-popover text-popover-foreground w-full max-w-sm rounded-xl border p-4 text-sm shadow-lg"
		role="dialog"
		aria-modal="true"
		aria-label="Port forward"
		data-port-forward
		tabindex="-1"
		onclick={(e) => e.stopPropagation()}
		onkeydown={() => {}}
	>
		<h3 class="font-semibold">Port forward</h3>
		<p class="text-muted-foreground mt-0.5 truncate text-xs">
			{target.kind === 'service' ? 'svc' : 'pod'}/{target.name} · {target.namespace}
		</p>

		<div class="mt-3 grid gap-3">
			<div>
				<div class="text-muted-foreground mb-1 text-xs">{target.kind === 'service' ? 'Service port' : 'Container port'}</div>
				{#if ports.length}
					<div class="flex flex-wrap gap-1" role="listbox" aria-label="Ports">
						{#each ports as port, i (port)}
							<button
								class="rounded-md border px-2 py-0.5 font-mono text-xs tabular-nums {i === cursor ? 'bg-primary text-primary-foreground border-primary' : 'hover:bg-muted'}"
								role="option"
								aria-selected={i === cursor}
								onclick={() => (cursor = i)}
							>
								{port}
							</button>
						{/each}
					</div>
				{:else}
					<input
						bind:this={remoteField}
						bind:value={remoteText}
						inputmode="numeric"
						placeholder="e.g. 8080"
						class="border-input bg-background h-8 w-32 rounded-md border px-2 font-mono text-sm"
					/>
					<p class="text-muted-foreground mt-1 text-xs">No ports declared; type the one it listens on.</p>
				{/if}
			</div>
			<label class="grid gap-1">
				<span class="text-muted-foreground text-xs">Local port on 127.0.0.1</span>
				<span class="flex items-center gap-2">
					<input
						bind:this={localField}
						bind:value={localText}
						oninput={() => (edited = true)}
						inputmode="numeric"
						placeholder="any free port"
						class="border-input bg-background h-8 w-32 rounded-md border px-2 font-mono text-sm"
					/>
					{#if remote > 0}<span class="text-muted-foreground font-mono text-xs">→ {remote}</span>{/if}
				</span>
			</label>
		</div>

		{#if error}<p class="text-destructive mt-3 text-xs break-words">{error}</p>{/if}

		<div class="mt-4 flex items-center justify-end gap-2">
			{#if ports.length > 1}<span class="text-muted-foreground mr-auto text-xs"><Kbd>↑</Kbd> <Kbd>↓</Kbd> port</span>{/if}
			<Button variant="outline" size="sm" onclick={onClose}>Cancel <Kbd>Esc</Kbd></Button>
			<Button size="sm" onclick={start} disabled={busy} data-port-forward-start>Forward <Kbd>Enter</Kbd></Button>
		</div>
	</div>
</div>
