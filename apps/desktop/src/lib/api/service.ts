import { invoke } from '@tauri-apps/api/core';

/** Status of the McpMux daemon service (macOS launchd agent). */
export interface ServiceStatus {
  /** True when a launchd agent was found and can be controlled. */
  configured: boolean;
  /** True when the app is attached to a daemon. */
  attached: boolean;
  /** True when the launchd job is running. */
  running: boolean;
  label: string | null;
  plistPath: string | null;
}

export async function getServiceStatus(): Promise<ServiceStatus> {
  return invoke<ServiceStatus>('service_status');
}

export async function startService(): Promise<void> {
  return invoke('service_start');
}

export async function stopService(): Promise<void> {
  return invoke('service_stop');
}

export async function restartService(): Promise<void> {
  return invoke('service_restart');
}
