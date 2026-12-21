// Фикстура TS: template literal с `http://` и regex-литерал с `//` (ловушки лексера),
// вызов invoke("plugin:mini|set_api_key") и импорт по tsconfig-paths (@core/*).
import React from "react";
import { invoke } from "@tauri-apps/api/core";
import { usedFn } from "./util";
import { HIDDEN_MINI } from "@core/registry";

const port = 20128;
const base = `http://127.0.0.1:${port}/api`;
const re = /https?:\/\//;

export async function boot(): Promise<void> {
  usedFn();
  console.log(base, re.source, HIDDEN_MINI);
  await invoke("plugin:mini|set_api_key", { key: React.version });
}