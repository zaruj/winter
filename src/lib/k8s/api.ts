import { Channel, invoke } from '@tauri-apps/api/core';

// Typed wrappers for the Kubernetes commands in src-tauri/src/commands.rs.
// Commands reject with an error message string.

export interface ContextInfo {
	name: string;
	cluster: string | null;
	user: string | null;
	namespace: string | null;
	server: string | null;
	current: boolean;
}

export interface ClusterInfo {
	context: string;
	server: string;
	version: string;
	platform: string;
}

export interface NamespaceSummary {
	name: string;
	status: string;
	created: string | null;
}

export interface DeploymentSummary {
	namespace: string;
	name: string;
	desired: number;
	ready: number;
	upToDate: number;
	available: number;
	images: string[];
	created: string | null;
}

export interface PodSummary {
	namespace: string;
	name: string;
	ready: number;
	containers: number;
	status: string;
	restarts: number;
	node: string | null;
	ip: string | null;
	created: string | null;
	containerNames: string[];
	defaultContainer: string | null;
	/** TCP ports the containers declare. */
	ports: number[];
}

export interface ServiceSummary {
	namespace: string;
	name: string;
	type: string;
	clusterIp: string | null;
	external: string[];
	ports: string[];
	created: string | null;
}

export interface IngressSummary {
	namespace: string;
	name: string;
	class: string | null;
	hosts: string[];
	addresses: string[];
	tls: boolean;
	created: string | null;
}

export interface PvcSummary {
	namespace: string;
	name: string;
	status: string;
	volume: string | null;
	capacity: string | null;
	accessModes: string[];
	storageClass: string | null;
	created: string | null;
}

export interface ConfigMapSummary {
	namespace: string;
	name: string;
	keys: number;
	created: string | null;
}

/** Secret values are never sent to the UI. */
export interface SecretSummary {
	namespace: string;
	name: string;
	type: string;
	keys: number;
	created: string | null;
}

/** Namespaced kinds and their summaries, keyed by the command suffix. */
export interface NamespacedKinds {
	deployments: DeploymentSummary;
	pods: PodSummary;
	services: ServiceSummary;
	ingresses: IngressSummary;
	pvcs: PvcSummary;
	configmaps: ConfigMapSummary;
	secrets: SecretSummary;
}
export type NamespacedKind = keyof NamespacedKinds;

export interface NodeSummary {
	name: string;
	/** `Ready`, `NotReady` or `Unknown`, plus `,SchedulingDisabled` when cordoned. */
	status: string;
	roles: string[];
	version: string;
	internalIp: string | null;
	externalIp: string | null;
	osImage: string;
	kernel: string;
	arch: string;
	runtime: string;
	/** Allocatable CPU in millicores. */
	cpuMillis: number | null;
	/** Allocatable memory in bytes. */
	memoryBytes: number | null;
	pods: number | null;
	taints: number;
	created: string | null;
}

export interface NodeDetail extends Omit<NodeSummary, 'taints'> {
	addresses: { type: string; address: string }[];
	conditions: {
		type: string;
		status: string;
		reason: string | null;
		message: string | null;
		lastTransition: string | null;
	}[];
	taints: { key: string; value: string | null; effect: string }[];
	labels: Record<string, string>;
	capacity: Record<string, string>;
	allocatable: Record<string, string>;
	podCidrs: string[];
	providerId: string | null;
	kubeProxy: string;
	images: number;
}

/** Usage now, from metrics-server. */
export interface NodeUsage {
	name: string;
	cpuMillis: number;
	memoryBytes: number;
}

/** A change to a listed item, sent after the list has loaded. */
export type Change<T> =
	| { type: 'applied'; item: T }
	| { type: 'deleted'; item: T }
	/** The watch could not resume and stopped: list again. */
	| { type: 'reset' };

/**
 * Where a list command delivers results: each page as it arrives, then every later change, and
 * the id of each watch started (to stop with `stopStream`).
 */
export interface Sink<T> {
	page: (items: T[]) => void;
	change: (change: Change<T>) => void;
	watching: (id: number) => void;
}

interface Listing {
	total: number;
	watch: number | null;
}

export function listContexts(): Promise<ContextInfo[]> {
	return invoke('k8s_contexts');
}

/** `fresh` drops any cached connection first, e.g. to pick up new credentials. */
export function connect(context: string, fresh = false): Promise<ClusterInfo> {
	return invoke('k8s_connect', { context, fresh });
}

/** Resolves once every page has been delivered; changes keep coming until the watch stops. */
export function streamNamespaces(context: string, sink: Sink<NamespaceSummary>) {
	return stream('k8s_namespaces', { context }, sink);
}

export function streamNodes(context: string, sink: Sink<NodeSummary>) {
	return stream('k8s_nodes', { context }, sink);
}

/** One node, as a list of one that is kept up to date. */
export function streamNode(context: string, name: string, sink: Sink<NodeDetail>) {
	return stream('k8s_node', { context, name }, sink);
}

/** Null when the cluster has no metrics-server. */
export function nodeUsage(context: string): Promise<NodeUsage[] | null> {
	return invoke('k8s_node_usage', { context });
}

/**
 * Streams a namespaced kind. `namespaces: null` lists across all namespaces; otherwise each
 * listed namespace is fetched in parallel into the same sink. `fields` is a field selector,
 * e.g. `spec.nodeName=node-1`.
 */
export async function streamKind<K extends NamespacedKind>(
	kind: K,
	context: string,
	namespaces: string[] | null,
	sink: Sink<NamespacedKinds[K]>,
	fields: string | null = null
): Promise<void> {
	const command = `k8s_${kind}`;
	await Promise.all(
		(namespaces ?? [null]).map((namespace) => stream(command, { context, namespace, fields }, sink))
	);
}

export interface Target {
	context: string;
	namespace: string;
	pod: string;
	container: string | null;
}

/** Follows a container log from the last `tailLines` lines. Returns an id for `stopStream`. */
export function streamLogs(
	target: Target,
	tailLines: number,
	onChunk: (bytes: ArrayBuffer) => void,
	onEnd: (error: string | null) => void
): Promise<number> {
	return invoke('k8s_logs', {
		...target,
		tailLines,
		onChunk: new Channel<ArrayBuffer>(onChunk),
		onEnd: new Channel<string | null>(onEnd)
	});
}

export function openPodShell(
	target: Target,
	cols: number,
	rows: number,
	onOutput: (bytes: ArrayBuffer) => void,
	onExit: (code: number | null) => void
): Promise<number> {
	return invoke('k8s_shell_open', {
		...target,
		cols,
		rows,
		onOutput: new Channel<ArrayBuffer>(onOutput),
		onExit: new Channel<number | null>(onExit)
	});
}

export function writePodShell(id: number, data: string): Promise<void> {
	return invoke('k8s_shell_write', { id, data });
}

export function resizePodShell(id: number, cols: number, rows: number): Promise<void> {
	return invoke('k8s_shell_resize', { id, cols, rows });
}

/** Stops a log stream or closes a pod shell. */
export function stopStream(id: number): Promise<void> {
	return invoke('k8s_stream_stop', { id });
}

async function stream<T>(command: string, args: Record<string, unknown>, sink: Sink<T>) {
	const listing = await invoke<Listing>(command, {
		...args,
		onPage: new Channel<T[]>(sink.page),
		onChange: new Channel<Change<T>>(sink.change)
	});
	if (listing.watch !== null) sink.watching(listing.watch);
}

/** A listable resource kind, as discovered from the API server. */
export interface ResourceKind {
	/** Empty for the core group. */
	group: string;
	version: string;
	kind: string;
	plural: string;
	singular: string;
	shortNames: string[];
	namespaced: boolean;
}

export interface TableColumn {
	name: string;
	type: string;
	format: string;
}

export interface TableRow {
	namespace: string | null;
	name: string;
	cells: string[];
}

export interface TablePage {
	columns: TableColumn[];
	rows: TableRow[];
}

/** Every kind the cluster can list, including custom resources. */
export function listResourceKinds(context: string): Promise<ResourceKind[]> {
	return invoke('k8s_resource_kinds', { context });
}

/**
 * Streams any kind as `kubectl get` prints it, then its changes. `namespaces: null` (or a
 * cluster-scoped kind) lists everything; otherwise each namespace is fetched in parallel.
 */
export async function streamTable(
	context: string,
	kind: ResourceKind,
	namespaces: string[] | null,
	onColumns: (columns: TableColumn[]) => void,
	sink: Sink<TableRow>
): Promise<void> {
	const list = async (namespace: string | null) => {
		const listing = await invoke<Listing>('k8s_table', {
			context,
			kind,
			namespace,
			onPage: new Channel<TablePage>((page) => {
				onColumns(page.columns);
				sink.page(page.rows);
			}),
			onChange: new Channel<Change<TableRow>>(sink.change)
		});
		if (listing.watch !== null) sink.watching(listing.watch);
	};
	await Promise.all(!namespaces || !kind.namespaced ? [list(null)] : namespaces.map(list));
}

export interface ObjectEvent {
	/** `Normal` or `Warning`. */
	type: string;
	reason: string;
	message: string;
	count: number;
	/** When it last happened (RFC 3339). */
	last: string | null;
	source: string | null;
}

export interface ObjectView {
	/** The object as the API returns it, without managedFields; Secret values hidden unless revealed. */
	object: Record<string, any>;
	yaml: string;
	events: ObjectEvent[];
	/** Why events could not be read; the object itself was. */
	eventsError: string | null;
}

/** One object of any kind with its YAML and events (`kubectl get -o yaml` + describe's events). */
export function getObject(
	context: string,
	kind: ResourceKind,
	namespace: string | null,
	name: string,
	reveal = false
): Promise<ObjectView> {
	return invoke('k8s_object', { context, kind, namespace, name, reveal });
}

// --- Argo CD -------------------------------------------------------------------------------

export interface AppRef {
	namespace: string;
	name: string;
}

/** The last (or current) operation of an Argo CD Application. */
export interface ArgoOperation {
	/** `Running`, `Terminating`, `Succeeded`, `Failed` or `Error`. */
	phase: string;
	message: string | null;
	started: string | null;
	finished: string | null;
	initiatedBy: string | null;
	automated: boolean;
}

export interface AppSummary {
	namespace: string;
	name: string;
	project: string;
	/** `Synced`, `OutOfSync` or `Unknown`. */
	sync: string;
	/** `Healthy`, `Progressing`, `Degraded`, `Suspended`, `Missing` or `Unknown`. */
	health: string;
	revision: string | null;
	repo: string | null;
	path: string | null;
	targetRevision: string | null;
	sources: number;
	destination: string;
	destinationNamespace: string | null;
	autoSync: boolean;
	prune: boolean;
	selfHeal: boolean;
	operation: ArgoOperation | null;
	/** A sync was asked for and has not finished. */
	pending: boolean;
	resources: number;
	outOfSync: number;
	/** Applications this one manages (app of apps). */
	children: AppRef[];
	created: string | null;
}

export interface SyncOptions {
	prune: boolean;
	dryRun: boolean;
	/** Also sync the apps it manages, after it has finished. */
	children: boolean;
}

export type SyncStep =
	| { state: 'requested'; app: string }
	| { state: 'waiting'; app: string }
	| { state: 'finished'; app: string; phase: string; message: string | null }
	| { state: 'failed'; app: string; error: string };

/** Every Argo CD Application in the cluster (all namespaces), then their changes. */
export function streamArgoApps(context: string, sink: Sink<AppSummary>) {
	return stream('k8s_argo_apps', { context, namespace: null, fields: null }, sink);
}

/** Asks Argo CD to sync an app; resolves when every sync was requested (parents finished). */
export function syncArgoApp(
	context: string,
	app: AppRef,
	options: SyncOptions,
	onStep: (step: SyncStep) => void
): Promise<void> {
	return invoke('k8s_argo_sync', { context, ...app, options, onStep: new Channel<SyncStep>(onStep) });
}

// --- usage ---------------------------------------------------------------------------------

/** A pod's CPU and memory now (all containers), from metrics-server. */
export interface PodUsage {
	namespace: string;
	name: string;
	cpuMillis: number;
	memoryBytes: number;
}

/** Null when the cluster has no metrics-server. `namespace: null` for all namespaces. */
export function podUsage(context: string, namespace: string | null): Promise<PodUsage[] | null> {
	return invoke('k8s_pod_usage', { context, namespace });
}

export interface PodStats {
	namespace: string;
	name: string;
	cpuMillis: number | null;
	memoryWorkingSet: number | null;
}

/** A node's usage from its kubelet. Network counters are totals; two readings give a rate. */
export interface NodeStats {
	time: string | null;
	cpuMillis: number | null;
	memoryWorkingSet: number | null;
	memoryAvailable: number | null;
	fsUsed: number | null;
	fsCapacity: number | null;
	imageFsUsed: number | null;
	imageFsCapacity: number | null;
	networkRx: number | null;
	networkTx: number | null;
	processes: number | null;
	maxProcesses: number | null;
	swapUsed: number | null;
	/** Percent of the last 10 s that some task waited (Linux PSI). */
	cpuPressure: number | null;
	memoryPressure: number | null;
	ioPressure: number | null;
	pods: PodStats[];
}

/** Null when the kubelet's stats cannot be read (e.g. no `nodes/proxy` permission). */
export function nodeStats(context: string, name: string): Promise<NodeStats | null> {
	return invoke('k8s_node_stats', { context, name });
}

// --- port forwarding -----------------------------------------------------------------------

export interface ForwardTarget {
	namespace: string;
	kind: 'pod' | 'service';
	name: string;
	port: number;
}

export interface PortForward {
	/** Stop it with `stopStream`. */
	id: number;
	context: string;
	target: ForwardTarget;
	localPort: number;
	/** Unix seconds. */
	started: number;
}

/** Without `localPort`, uses the target's port when free and not privileged, else any. */
export function startPortForward(
	context: string,
	target: ForwardTarget,
	localPort: number | null
): Promise<PortForward> {
	return invoke('k8s_port_forward', { context, target, localPort });
}

export function listPortForwards(): Promise<PortForward[]> {
	return invoke('k8s_port_forwards');
}

/** Opens an http(s) URL in the default browser. */
export function openWebUrl(url: string): Promise<void> {
	return invoke('open_web_url', { url });
}
