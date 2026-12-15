const entry = document.querySelector("script[data-preview]");
const status = document.getElementById("preview-status");
const endpoint = new URL(entry.dataset.preview + "/updates", location.href);
endpoint.protocol = location.protocol === "https:" ? "wss:" : "ws:";
let retry = 500;
function connect() {
  const socket = new WebSocket(endpoint);
  socket.addEventListener("open", () => { retry = 500; status.textContent = "Live updates connected."; });
  socket.addEventListener("message", ({ data }) => {
    const update = JSON.parse(data);
    if (update.closed || update.revision !== entry.dataset.revision) location.reload();
  });
  socket.addEventListener("close", () => {
    status.textContent = "Reconnecting live updates…";
    setTimeout(connect, retry);
    retry = Math.min(retry * 2, 15000);
  });
}
document.addEventListener("submit", (event) => {
  if (event.target.method === "post") event.preventDefault();
});
connect();
