// Entry point: mount React, then open the socket.

import { StrictMode } from "react";
import { createRoot } from "react-dom/client";

import { App } from "./ui.js";
import { connect, LOG } from "./store.js";

LOG("boot: IskIn Web UI (React)");

const host = document.getElementById("root");
if (!host) {
  document.body.innerHTML =
    '<div style="padding:20px;color:red;">Failed: #root is missing from index.html</div>';
} else {
  try {
    createRoot(host).render(
      <StrictMode>
        <App />
      </StrictMode>,
    );
    connect();
  } catch (e) {
    LOG("boot error:", e);
    document.body.innerHTML = `<div style="padding:20px;color:red;">Failed: ${e}</div>`;
  }
}
