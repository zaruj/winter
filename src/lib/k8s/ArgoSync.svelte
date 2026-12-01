<script lang="ts">
	import Kbd from '#lib/components/Kbd.svelte';
	import { Button } from '#lib/components/ui/button/index.js';
	import { Checkbox } from '#lib/components/ui/checkbox/index.js';
	import { plain } from '#lib/keys.svelte.js';
	import type { AppRef, AppSummary, SyncOptions } from './api.js';
	import { shortRevision } from './argo.js';

	// Confirms an Argo CD sync before it starts, as the Argo CD UI does. Keys: Enter syncs,
	// Esc cancels, p / d / c toggle the options.

	let {
		app,
		below,
		onSync,
		onClose
	}: {
		app: AppSummary;
		/** Apps managed by this one, recursively (empty unless it is an app of apps). */
		below: AppRef[];
		onSync: (options: SyncOptions) => void;
		onClose: () => void;
	} = $props();

	let prune = $state(false);
	let dryRun = $state(false);
	let children = $state(true);

	function sync() {
		onSync({ prune, dryRun, children: children && below.length > 0 });
	}

	/** Called by the page before its own keys, while this is open. */
	export function handleKey(event: KeyboardEvent): boolean {
		if (event.key === 'Escape') onClose();
		else if (event.key === 'Enter') sync();
		else if (plain(event) && event.key === 'p') prune = !prune;
		else if (plain(event) && event.key === 'd') dryRun = !dryRun;
		else if (plain(event) && event.key === 'c' && below.length) children = !children;
		else if (event.key === 'Tab' || event.metaKey) return false;
		// Everything else is swallowed, so list keys do not act behind the dialog.
		return true;
	}

	const SHOWN = 8;
</script>

<div class="absolute inset-0 z-30 flex items-start justify-center bg-black/30 p-4 pt-12" role="presentation" onclick={onClose}>
	<div
		class="bg-popover text-popover-foreground w-full max-w-md rounded-xl border p-4 text-sm shadow-lg"
		role="dialog"
		aria-modal="true"
		aria-label="Sync {app.name}"
		data-argo-sync
		tabindex="-1"
		onclick={(e) => e.stopPropagation()}
		onkeydown={() => {}}
	>
		<h3 class="font-semibold">Sync {app.name}</h3>
		<dl class="text-muted-foreground mt-2 grid grid-cols-[auto_1fr] gap-x-3 gap-y-0.5 text-xs">
			<dt>From</dt>
			<dd class="truncate" title={app.repo ?? ''}>
				{app.repo ?? '-'}{app.path ? ` · ${app.path}` : ''}{app.sources > 1 ? ` (+${app.sources - 1} sources)` : ''}
			</dd>
			<dt>Revision</dt>
			<dd>{app.targetRevision || 'HEAD'} <span class="opacity-70">(now {shortRevision(app.revision)})</span></dd>
			<dt>To</dt>
			<dd class="truncate">{app.destination}</dd>
			<dt>State</dt>
			<dd>
				{app.sync}{app.outOfSync ? ` (${app.outOfSync} of ${app.resources} out of sync)` : ''} · {app.health}
				{app.autoSync ? ' · auto-sync on' : ''}
			</dd>
		</dl>

		<div class="mt-3 grid gap-2">
			<label class="flex items-start gap-2">
				<Checkbox checked={prune} onCheckedChange={(v) => (prune = v === true)} class="mt-0.5" />
				<span>
					Prune <Kbd>p</Kbd>
					<span class="text-muted-foreground block text-xs">Delete resources that are no longer in Git.</span>
				</span>
			</label>
			<label class="flex items-start gap-2">
				<Checkbox checked={dryRun} onCheckedChange={(v) => (dryRun = v === true)} class="mt-0.5" />
				<span>
					Dry run <Kbd>d</Kbd>
					<span class="text-muted-foreground block text-xs">Compare only; nothing is changed.</span>
				</span>
			</label>
			{#if below.length}
				<label class="flex items-start gap-2">
					<Checkbox checked={children} onCheckedChange={(v) => (children = v === true)} class="mt-0.5" />
					<span class="min-w-0">
						Then sync its {below.length} app{below.length === 1 ? '' : 's'} <Kbd>c</Kbd>
						<span class="text-muted-foreground block text-xs">
							After {app.name} finishes: {below.slice(0, SHOWN).map((a) => a.name).join(', ')}{below.length > SHOWN
								? `, and ${below.length - SHOWN} more`
								: ''}
						</span>
					</span>
				</label>
			{/if}
		</div>

		{#if prune && !dryRun}
			<p class="mt-3 text-xs text-amber-600 dark:text-amber-400">
				Prune deletes from the cluster whatever {children && below.length ? 'these apps' : 'this app'} no longer has in Git.
			</p>
		{/if}

		<div class="mt-4 flex justify-end gap-2">
			<Button variant="outline" size="sm" onclick={onClose}>Cancel <Kbd>Esc</Kbd></Button>
			<Button size="sm" onclick={sync} data-argo-sync-confirm>
				{dryRun ? 'Dry run' : 'Sync'}{children && below.length ? ` ${below.length + 1} apps` : ''} <Kbd>Enter</Kbd>
			</Button>
		</div>
	</div>
</div>
