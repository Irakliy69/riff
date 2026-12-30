(() => {
  const ID = "bpaebpngddpfjelfoaongfojhoeiofbm";
  const heading = document.querySelector("#heading");
  const message = document.querySelector("#message");
  const setup = document.querySelector("#setup");
  const token = location.hash.slice(1) || sessionStorage.getItem("riff-pair");
  history.replaceState(null, "", "/riff/connect");
  if (!/^[a-f0-9]{64}$/.test(token || "")) {
    heading.textContent = "Начните вход из Riff";
    message.textContent = "Закройте эту вкладку и нажмите «Через Google в браузере» в приложении.";
    return;
  }
  sessionStorage.setItem("riff-pair",token);
  const isEdge = /\bEdg\//.test(navigator.userAgent);
  if (isEdge) document.querySelector("#extensions").textContent = "edge://extensions";
  document.querySelector("#retry").onclick = () => location.reload();
  function install() {
    heading.textContent = "Подключите Riff Link";
    message.textContent = "Для входа через Google нужно один раз установить расширение в Chrome или Edge.";
    setup.hidden = false;
  }
  if (!globalThis.chrome?.runtime?.sendMessage) { install(); return; }
  try {
    chrome.runtime.sendMessage(ID, { type:"connect", token }, reply => {
      if (chrome.runtime.lastError || !reply?.accepted) { install(); return; }
      sessionStorage.removeItem("riff-pair");
      message.textContent = "Подтвердите подключение в этой вкладке.";
    });
  } catch { install(); }
})();
