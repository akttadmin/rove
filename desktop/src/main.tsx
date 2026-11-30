import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import { App } from "./App";
import "./styles/app.css";
import "./styles/pages.css";
import "./styles/tour.css";

import { call, inApp } from "./lib/ipc";
import { markPlatform } from "./lib/platform";

markPlatform();

if (inApp) {
  void call<string>("demo_mode").then(async (mode) => {
    if (mode !== "off") (await import("./tour/demo")).installDemo(mode === "auto");
  });
  void call<boolean>("selftest_enabled").then(async (on) => {
    if (on) (await import("./lib/selftest")).selftest();
  });
}

createRoot(document.getElementById("root")!).render(
  <StrictMode>
    <App />
  </StrictMode>,
);
