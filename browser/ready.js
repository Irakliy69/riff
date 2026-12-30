// Isolated world. No DOM access here. Only the opted-in tab gets the player code.
if (window.top === window) chrome.runtime.sendMessage({ type: "document" }).catch(() => {});
