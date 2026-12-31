(() => {
  const fields = location.hash.slice(1).split("/");
  history.replaceState(null, "", "pair.html");
  const button = document.querySelector("#confirm");
  const existing = document.querySelector("#existing");
  const fail = () => {
    document.querySelector("#message").textContent = "Подключение истекло или Riff закрыт. Начните вход заново из приложения.";
    button.hidden = existing.hidden = true;
  };
  if (fields.length !== 2 || !/^[0-9]{4,5}$/.test(fields[0]) || !/^[0-9a-f]{64}$/.test(fields[1])) {
    fail();
    return;
  }
  for (const choice of [button, existing]) choice.addEventListener("click", async event => {
    if (!event.isTrusted || button.disabled) return;
    button.disabled = existing.disabled = true;
    choice.textContent = "Подключаем…";
    try {
      const result = await chrome.runtime.sendMessage({
        type:"approved",port:Number(fields[0]),token:fields[1],existing:choice === existing
      });
      if (!result?.ok) fail();
    } catch { fail(); }
  });
})();
