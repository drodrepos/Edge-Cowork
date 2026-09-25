import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { buildXlsx, type XlsxSpec } from "./xlsx";

interface Request {
  id: string;
  op: "xlsx_create";
  spec: XlsxSpec;
}

await listen<Request>("docengine://request", async ({ payload }) => {
  try {
    const bytes = await buildXlsx(payload.spec);
    await invoke("docengine_reply", bytes, {
      headers: { "x-request": payload.id },
    });
  } catch (e) {
    await invoke("docengine_fail", {
      id: payload.id,
      message: e instanceof Error ? e.message : String(e),
    });
  }
});
await invoke("docengine_ready");
