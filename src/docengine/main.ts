import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { buildDocx, type DocxSpec } from "./docx";
import { buildPptx, type PptxSpec } from "./pptx";
import { buildXlsx, type XlsxSpec } from "./xlsx";

type Request =
  | { id: string; op: "xlsx_create"; spec: XlsxSpec }
  | { id: string; op: "docx_create"; spec: DocxSpec }
  | { id: string; op: "pptx_create"; spec: PptxSpec };

function build(request: Request): Promise<Uint8Array> {
  switch (request.op) {
    case "xlsx_create":
      return buildXlsx(request.spec);
    case "docx_create":
      return buildDocx(request.spec);
    case "pptx_create":
      return buildPptx(request.spec);
  }
}

await listen<Request>("docengine://request", async ({ payload }) => {
  try {
    const bytes = await build(payload);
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
