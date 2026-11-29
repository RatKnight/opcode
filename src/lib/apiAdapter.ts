/**
 * API adapter (RatKnight fork).
 *
 * Upstream also had a "web mode" that sent every command over REST/WebSocket
 * to the unauthenticated opcode-web server, and silently fell back to it when
 * a Tauri invoke failed. That server is removed in this fork, so commands only
 * go through Tauri IPC and failures are reported as failures.
 */

import { invoke } from "@tauri-apps/api/core";

// Extend Window interface for Tauri
declare global {
  interface Window {
    __TAURI__?: any;
    __TAURI_METADATA__?: any;
    __TAURI_INTERNALS__?: any;
  }
}

let isTauriEnvironment: boolean | null = null;

function detectEnvironment(): boolean {
  if (isTauriEnvironment !== null) {
    return isTauriEnvironment;
  }
  isTauriEnvironment =
    typeof window !== "undefined" &&
    !!(window.__TAURI__ || window.__TAURI_METADATA__ || window.__TAURI_INTERNALS__);
  return isTauriEnvironment;
}

/**
 * Call a backend command. Parameters are not logged, since they can contain
 * prompts and file contents.
 */
export async function apiCall<T>(command: string, params?: any): Promise<T> {
  if (!detectEnvironment()) {
    throw new Error(`opcode must run inside the desktop app (command: ${command})`);
  }
  return invoke<T>(command, params);
}

/**
 * Whether the app runs inside the Tauri desktop runtime.
 */
export function isTauriRuntime(): boolean {
  return detectEnvironment();
}

/**
 * Get environment info for debugging
 */
export function getEnvironmentInfo() {
  return {
    isTauri: detectEnvironment(),
    userAgent: navigator.userAgent,
    location: window.location.href,
  };
}

/**
 * Kept for compatibility with App.tsx; web mode no longer exists.
 */
export function initializeWebMode() {}
