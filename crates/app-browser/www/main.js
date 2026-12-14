import init from "./app_browser.js";

const status = document.getElementById("status");
try {
  await init();
  status.remove();
} catch (error) {
  console.error(error);
  status.textContent = `kubeslop could not start: ${error.message ?? error}`;
}
