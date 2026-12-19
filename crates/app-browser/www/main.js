import init from "./app_browser.js";

const status = document.getElementById("status");
try {
  // The app takes the status over from here: it says why it can't connect, and removes the
  // status once the interface starts.
  await init();
} catch (error) {
  console.error(error);
  status.textContent = `kubeslop could not start: ${error.message ?? error}`;
}
