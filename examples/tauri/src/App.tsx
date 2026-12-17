import { createClient } from "@rspc/client";
import { tauriTransport } from "@rspc/tauri";

import type { Procedures } from "../../bindings";

import "./App.css";

const client = createClient<Procedures>({ transport: tauriTransport() });

function App() {
  void client.sendMsg.query("bruh").then(console.log);

  return (
    <main class="container">
      <h1>Welcome to Tauri + Solid</h1>
    </main>
  );
}

export default App;
