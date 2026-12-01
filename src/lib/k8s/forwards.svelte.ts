import {
	listPortForwards,
	openWebUrl,
	startPortForward,
	stopStream,
	type ForwardTarget,
	type PortForward
} from './api.js';

// Port forwards run in the app's core and outlive pages; this mirrors them for the GUI.

class Forwards {
	items = $state<PortForward[]>([]);

	/** Picks up forwards started before this page loaded (e.g. after a reload). */
	async refresh() {
		this.items = await listPortForwards();
	}

	async start(context: string, target: ForwardTarget, localPort: number | null): Promise<PortForward> {
		const forward = await startPortForward(context, target, localPort);
		this.items = [...this.items, forward];
		return forward;
	}

	async stop(id: number) {
		await stopStream(id);
		this.items = this.items.filter((f) => f.id !== id);
	}

	open(forward: PortForward) {
		return openWebUrl(forwardUrl(forward));
	}
}

export const forwards = new Forwards();

/** https for the usual TLS ports, else http. */
export function forwardUrl(f: PortForward): string {
	const tls = [443, 8443].includes(f.target.port);
	return `${tls ? 'https' : 'http'}://localhost:${f.localPort}`;
}

export const forwardLabel = (f: PortForward) =>
	`${f.target.kind === 'service' ? 'svc' : 'pod'}/${f.target.name}:${f.target.port}`;

/** Local port to suggest: the same port, moved above 1024 when it is privileged (80 → 8080). */
export const suggestLocal = (port: number) => (port < 1024 ? port + 8000 : port);

/** Ports of a service as `kubectl get` prints them (`80/TCP`, `80:30080/TCP`), TCP only. */
export function servicePorts(ports: string[]): number[] {
	return ports
		.filter((p) => p.endsWith('/TCP'))
		.map((p) => Number.parseInt(p, 10))
		.filter((n) => Number.isInteger(n) && n > 0);
}
