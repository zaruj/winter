<script lang="ts" module>
	/** A titled part of a details view: facts, a table and/or key=value chips. */
	export interface Section {
		title: string;
		facts?: [string, string][];
		table?: { columns: string[]; rows: string[][] } | null;
		chips?: [string, string][];
	}
</script>

<script lang="ts">
	// Renders details the same way everywhere: Kubernetes objects and AWS resources.
	let { sections }: { sections: Section[] } = $props();

	/** Values longer than this get a line of their own instead of a pill. */
	const LONG = 48;

	/** `app.kubernetes.io/name` → [`app.kubernetes.io/`, `name`], so the prefix can be quieter. */
	function splitKey(key: string): [string, string] {
		const slash = key.lastIndexOf('/');
		return slash < 0 ? ['', key] : [key.slice(0, slash + 1), key.slice(slash + 1)];
	}
</script>

{#each sections as section (section.title)}
	<section>
		<h3 class="text-muted-foreground mb-1 text-[11px] font-medium tracking-wide uppercase">{section.title}</h3>
		{#if section.facts?.length}
			<dl class="grid grid-cols-[max-content_minmax(0,1fr)] gap-x-3 gap-y-0.5">
				{#each section.facts as [label, value] (label)}
					<dt class="text-muted-foreground">{label}</dt>
					<dd class="min-w-0 break-words select-text">{value}</dd>
				{/each}
			</dl>
		{/if}
		{#if section.table}
			{#if section.table.rows.length}
				<div class="overflow-x-auto">
					<table class="w-full">
						<thead class="text-muted-foreground">
							<tr>
								{#each section.table.columns as c (c)}<th class="py-0.5 pr-3 text-left font-medium">{c}</th>{/each}
							</tr>
						</thead>
						<tbody>
							{#each section.table.rows as row, r (r)}
								<tr class="border-t align-top">
									{#each row as cell, c (c)}
										<td class="py-0.5 pr-3 break-words select-text {c === 0 ? 'font-medium' : ''}">{cell}</td>
									{/each}
								</tr>
							{/each}
						</tbody>
					</table>
				</div>
			{:else}
				<p class="text-muted-foreground">None</p>
			{/if}
		{/if}
		{#if section.chips?.length}
			{@const short = section.chips.filter(([, v]) => v.length <= LONG)}
			{@const long = section.chips.filter(([, v]) => v.length > LONG)}
			{#if short.length}
				<div class="flex flex-wrap gap-1.5" data-chips>
					{#each short as [k, v] (k)}
						{@const [prefix, name] = splitKey(k)}
						<span
							class="border-border/70 inline-flex max-w-full min-w-0 overflow-hidden rounded-md border font-mono text-[11px] leading-5 select-text"
							title="{k}{v ? `=${v}` : ''}"
							data-chip
						>
							<span class="bg-muted/60 min-w-0 truncate px-1.5">
								{#if prefix}<span class="text-muted-foreground">{prefix}</span>{/if}<span class="text-foreground">{name}</span>
							</span>
							{#if v}
								<span class="min-w-0 truncate border-l border-sky-500/25 bg-sky-500/10 px-1.5 font-medium text-sky-700 dark:text-sky-300">{v}</span>
							{/if}
						</span>
					{/each}
				</div>
			{/if}
			{#if long.length}
				<dl class="mt-1.5 grid gap-1.5" data-chips-long>
					{#each long as [k, v] (k)}
						{@const [prefix, name] = splitKey(k)}
						<div class="bg-muted/40 min-w-0 rounded-md border px-2 py-1 font-mono text-[11px]">
							<dt class="truncate" title={k}>
								{#if prefix}<span class="text-muted-foreground">{prefix}</span>{/if}<span>{name}</span>
							</dt>
							<dd class="text-muted-foreground line-clamp-3 break-all select-text" title={v}>{v}</dd>
						</div>
					{/each}
				</dl>
			{/if}
		{/if}
	</section>
{/each}
