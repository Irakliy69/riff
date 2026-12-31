(() => {
  const ID = "bpaebpngddpfjelfoaongfojhoeiofbm";
  const heading = document.querySelector("#heading");
  const message = document.querySelector("#message");
  const setup = document.querySelector("#setup");
  let token = location.hash.slice(1);
  if (!token) {
    try { token = sessionStorage.getItem("riff-pair"); } catch { /* Storage may be disabled. */ }
  }
  history.replaceState(null, "", "/riff/connect");
  if (!/^[a-f0-9]{64}$/.test(token || "")) {
    heading.textContent = "Начните вход из Riff";
    message.textContent = "Закройте эту вкладку и нажмите «Через Google в браузере» в приложении.";
    return;
  }
  let stored = false;
  try { sessionStorage.setItem("riff-pair",token); stored = true; } catch { /* Keep it in memory. */ }
  const isEdge = /\bEdg\//.test(navigator.userAgent);
  if (isEdge) document.querySelector("#extensions").textContent = "edge://extensions";
  document.querySelector("#retry").onclick = () => {
    if (stored) location.reload();
    else connect();
  };
  function install() {
    heading.textContent = "Подключите Riff Link";
    message.textContent = "Установите или обновите расширение в Chrome или Edge.";
    setup.hidden = false;
  }
  function connect() {
    if (!globalThis.chrome?.runtime?.sendMessage) { install(); return; }
    try {
      // Older workers cannot recheck a completed sign-in. Offer a reload before login.
      chrome.runtime.sendMessage(ID, { type:"connect-v4", token }, reply => {
        if (chrome.runtime.lastError || !reply?.accepted) { install(); return; }
        try { sessionStorage.removeItem("riff-pair"); } catch { /* Nothing to persist. */ }
        setup.hidden = true;
        message.textContent = "Подтвердите подключение в этой вкладке.";
      });
    } catch { install(); }
  }
  connect();
})();
