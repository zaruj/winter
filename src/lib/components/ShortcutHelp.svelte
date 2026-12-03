<script lang="ts">
	import * as Dialog from '#lib/components/ui/dialog/index.js';
	import Kbd from './Kbd.svelte';

	let { open = $bindable(false) }: { open?: boolean } = $props();

	const groups: { title: string; keys: [string[], string][] }[] = [
		{
			title: 'Everywhere',
			keys: [
				[['Esc'], 'Back (outside the terminal)'],
				[['⌘', '['], 'Back'],
				[['?'], 'This help']
			]
		},
		{
			title: 'Home',
			keys: [
				[['k'], 'Kubernetes'],
				[['t'], 'Terminal'],
				[['a'], 'AWS'],
				[['g'], 'GitHub Actions'],
				[['/'], 'Search services, Enter opens the first'],
				[['←', '↑', '→', '↓'], 'Move, then Enter']
			]
		},
		{
			title: 'Clusters',
			keys: [
				[['type'], 'Search'],
				[['↑', '↓'], 'Move (or Ctrl+K / Ctrl+J)'],
				[['Enter'], 'Open cluster'],
				[['Esc'], 'Clear search, then back']
			]
		},
		{
			title: 'Cluster',
			keys: [
				[[':'], 'Any resource (e.g. :sts, :po argocd), or a namespace to filter by (e.g. :argocd)'],
				[['j', 'k'], 'Move down / up'],
				[['g', 'G'], 'Top / bottom'],
				[['Tab'], 'Switch j / k between the sidebar and the list (Enter or Esc: back to the list)'],
				[['1–9'], 'Namespaces … Secrets, Nodes (numbers in the sidebar)'],
				[['[', ']'], 'Previous / next in the sidebar'],
				[['Space'], 'Tick namespace'],
				[['Enter'], 'Open namespace, node details, pod logs'],
				[['d'], 'Details of the selected item, beside the list (as kubectl describe)'],
				[['y'], 'YAML of the selected item, beside the list'],
				[['J', 'K'], 'Scroll the details / YAML (Esc closes)'],
				[['x'], 'Show / hide Secret values in that panel'],
				[['0'], 'All namespaces'],
				[['l'], 'Pod logs (opens below)'],
				[['L'], 'Show and focus / hide logs and shells'],
				[['⌘', 'J'], 'Switch between the list and the dock'],
				[['s'], 'Shell in pod (opens below); sync an Argo CD app (:apps)'],
				[['f'], 'Port forward the selected pod or service to localhost'],
				[['F'], 'Running port forwards (o open in browser, x stop)'],
				[['o'], 'Open the selected ingress in the browser'],
				[['/'], 'Filter'],
				[['r'], 'Refresh']
			]
		},
		{
			title: 'Argo CD sync (s on an app)',
			keys: [
				[['p'], 'Prune: delete what is no longer in Git'],
				[['d'], 'Dry run'],
				[['c'], 'App of apps: then sync the apps it manages'],
				[['Enter'], 'Sync'],
				[['Esc'], 'Cancel']
			]
		},
		{
			title: 'Node details (Enter on a node)',
			keys: [
				[['j', 'k'], 'Move in the node’s pods (pages turn by themselves)'],
				[['l', 'Enter'], 'Pod logs'],
				[['s'], 'Shell in pod'],
				[['r'], 'Refresh'],
				[['Esc'], 'Back to the nodes']
			]
		},
		{
			title: 'Logs (bottom; click or L to focus)',
			keys: [
				[['j', 'k'], 'Scroll'],
				[['u', 'd'], 'Page up / down'],
				[['g', 'G'], 'Top / bottom'],
				[['[', ']'], 'Previous / next log'],
				[['x'], 'Close log (or ⌘W)'],
				[['s'], 'Shell in pod'],
				[['Esc'], 'Back to the list']
			]
		},
		{
			title: 'Shell (bottom)',
			keys: [
				[['type'], 'Keys go to the shell, Esc too'],
				[['⌘', 'J'], 'Back to the list'],
				[['⌘', 'W'], 'Close the shell'],
				[['exit'], 'Closes the tab too']
			]
		},
		{
			title: 'AWS',
			keys: [
				[['type'], 'Search profiles, then Enter'],
				[[':'], 'Service or region (e.g. :eks, :alb us-east-1, :ap-southeast-1)'],
				[['1–9'], 'Services in sidebar order (Route 53 and Cost via : or [ ])'],
				[['Tab'], 'Switch j / k between the sidebar and the list'],
				[['d'], 'Details of the selected resource, beside the list (Enter opens too)'],
				[['J', 'K'], 'Scroll the details (Esc closes)'],
				[['Enter'], 'Route 53: a zone\'s records'],
				[['f'], 'Route 53 record: flow graph to its load balancers and targets (h j k l move, r again)'],
				[['s'], 'In a flow graph: simulate traffic from an IP (port, host, path optional); where it stops turns red'],
				[['[', ']'], 'Previous / next service'],
				[['j', 'k'], 'Move'],
				[['/'], 'Filter'],
				[['r'], 'Refresh (on Cost overview: only the cost, which AWS bills)']
			]
		},
		{
			title: 'Network Explorer (AWS › Networking)',
			keys: [
				[['type'], 'Search VPCs, subnets, security groups, ALBs, NLBs, target groups, gateways in every account'],
				[['↑', '↓'], 'Move (j / k outside the search)'],
				[['Enter'], 'Graph: what the resource leads to'],
				[['s'], 'Simulate traffic from an IP through the graph'],
				[['h', 'j', 'k', 'l'], 'Move in the graph'],
				[['r'], 'Search the accounts again; in the graph: trace again'],
				[['Esc'], 'Close the simulation, then back to the search']
			]
		},
		{
			title: 'GitHub',
			keys: [
				[['type'], 'Search repositories, or owner/name, then Enter'],
				[['[', ']'], 'Previous / next workflow'],
				[['Enter'], 'Run: jobs and steps; on a job: its log'],
				[['j', 'k'], 'Move'],
				[['o'], 'Open on GitHub'],
				[['/'], 'Filter'],
				[['r'], 'Refresh']
			]
		},
		{
			title: 'Terminal',
			keys: [
				[['⌘', 'T'], 'New tab'],
				[['⌘', 'W'], 'Close tab'],
				[['⌘', '1–9'], 'Switch tab'],
				[['⌘', '['], 'Leave (Esc goes to the shell)']
			]
		}
	];
</script>

<Dialog.Root bind:open>
	<Dialog.Content class="max-h-[85vh] overflow-auto sm:max-w-lg">
		<Dialog.Header>
			<Dialog.Title>Keyboard shortcuts</Dialog.Title>
		</Dialog.Header>
		<div class="grid gap-5">
			{#each groups as group (group.title)}
				<section>
					<h3 class="text-muted-foreground mb-2 text-xs font-medium uppercase">{group.title}</h3>
					<dl class="grid gap-1.5 text-sm">
						{#each group.keys as [keys, label] (label)}
							<div class="flex items-center justify-between gap-4">
								<dt>{label}</dt>
								<dd class="flex gap-1">
									{#each keys as key (key)}<Kbd>{key}</Kbd>{/each}
								</dd>
							</div>
						{/each}
					</dl>
				</section>
			{/each}
		</div>
	</Dialog.Content>
</Dialog.Root>
