import { invoke, isTauri } from "@tauri-apps/api/core";
import type { BatchResult, DownloadDefaults, DownloadQueue, GlobalProxySettings, ParsedDownloadInput, PartialExport, QueueSettings, TaskDiagnostics, TaskPage, TaskSnapshot, TaskSpec } from "../types/task";

export const desktopAvailable = isTauri();
export const downloadApi = {
  parse: (input: string) => invoke<ParsedDownloadInput>("parse_download_input", { input }),
  defaults: () => invoke<DownloadDefaults>("get_download_defaults"),
  getGlobalProxy: () => invoke<GlobalProxySettings>("get_global_proxy"),
  setGlobalProxy: (settings: GlobalProxySettings) => invoke<GlobalProxySettings>("set_global_proxy", { settings }),
  getQueueSettings: () => invoke<QueueSettings>("get_queue_settings"),
  setQueueSettings: (settings: QueueSettings) => invoke<QueueSettings>("set_queue_settings", { settings }),
  queue: () => invoke<DownloadQueue>("get_download_queue"),
  prioritize: (id: string) => invoke<TaskSnapshot>("prioritize_task", { id }),
  pauseAll: () => invoke<BatchResult>("pause_all_tasks"),
  resumeAll: () => invoke<BatchResult>("resume_all_tasks"),
  exportIncomplete: (id: string) => invoke<PartialExport | null>("export_incomplete_task", { id }),
  chooseDirectory: () => invoke<string | null>("choose_download_directory"),
  create: (spec: TaskSpec) => invoke<TaskSnapshot>("create_http_task", { request: { spec } }),
  list: (offset: number, limit: number) => invoke<TaskPage>("list_tasks", { offset, limit }),
  diagnostics: (id: string) => invoke<TaskDiagnostics | null>("get_task_diagnostics", { id }),
  cancel: (id: string) => invoke<TaskSnapshot>("cancel_task", { id }),
  pause: (id: string) => invoke<TaskSnapshot>("pause_task", { id }),
  resume: (id: string) => invoke<TaskSnapshot>("resume_task", { id }),
  retry: (id: string) => invoke<TaskSnapshot>("retry_task", { id }),
  updateOptions: (id: string, spec: TaskSpec, expectedRevision: number) => invoke<TaskSnapshot>("update_task_options", { id, spec, expectedRevision }),
  copySource: (id: string) => invoke<void>("copy_task_source", { id }),
  delete: (id: string, deleteFiles = false) => invoke<void>("delete_task", { id, deleteFiles }),
  openDirectory: (id: string) => invoke<void>("open_task_directory", { id }),
};

export function errorMessage(error: unknown): string {
  if (typeof error === "string") return error;
  if (error instanceof Error) return error.message;
  if (error && typeof error === "object" && "message" in error) return String(error.message);
  return "操作未完成，请稍后重试。";
}
