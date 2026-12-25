export function getStatus(): Promise<{
  supported: boolean;
  installed: boolean;
  running: boolean;
  version: string | null;
  port: number;
  data_dir: string;
  daemon_pid: number | null;
  combo: unknown | null;
  message: string;
}>;
export function start(): Promise<unknown>;
export function stop(): Promise<unknown>;
export function openDashboard(): Promise<string>;
