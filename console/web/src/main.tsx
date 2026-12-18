import { createRoot } from "react-dom/client";
import { api } from "./api";
import { App } from "./App";

// Errors in the page go to the app's log, the first few.
let left = 10;
const report = (e: unknown) => { if (left-- > 0) api("POST", "/api/problem", e instanceof Error ? e.stack ?? e.message : String(e)).catch(() => {}); };
addEventListener("error", (e) => report(e.error ?? e.message));
addEventListener("unhandledrejection", (e) => report(e.reason));

createRoot(document.getElementById("root")!, { onUncaughtError: report }).render(<App />);
