import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import base from "@/design/base.css?inline";
import prose from "@/design/prose.css?inline";
import primitives from "@/components/ui/primitives.css?inline";
import { Help } from "@/components/help/Help";

const shared = document.createElement("style");
shared.textContent = [base, prose, primitives].join("\n");
document.head.prepend(shared);

const dark = window.matchMedia("(prefers-color-scheme: dark)");
const paint = () => {
  document.documentElement.dataset.theme = dark.matches ? "dark" : "light";
};
paint();
dark.addEventListener("change", paint);

createRoot(document.getElementById("root")!).render(
  <StrictMode>
    <Help />
  </StrictMode>,
);
