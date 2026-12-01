// Dark by default; a light theme can be chosen and is remembered. `app.html` starts dark so the
// window never flashes white, and the native window (title bar) follows the choice.

import { getCurrentWindow } from '@tauri-apps/api/window';

export type ThemeMode = 'dark' | 'light';

const KEY = 'winter.theme';

function stored(): ThemeMode {
	try {
		return localStorage.getItem(KEY) === 'light' ? 'light' : 'dark';
	} catch {
		return 'dark';
	}
}

export const theme = $state({ mode: 'dark' as ThemeMode });

function apply(mode: ThemeMode) {
	const root = document.documentElement;
	root.classList.toggle('dark', mode === 'dark');
	root.style.colorScheme = mode;
	// Outside Tauri (or without the permission) only the page changes.
	getCurrentWindow()
		.setTheme(mode)
		.catch(() => {});
}

/** Applies the remembered theme; call once at startup. */
export function initTheme() {
	theme.mode = stored();
	apply(theme.mode);
}

export function setTheme(mode: ThemeMode) {
	theme.mode = mode;
	try {
		localStorage.setItem(KEY, mode);
	} catch {
		// Not remembered; still applied.
	}
	apply(mode);
}

export function toggleTheme() {
	setTheme(theme.mode === 'dark' ? 'light' : 'dark');
}
