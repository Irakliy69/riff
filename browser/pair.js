(() => {
  const fields = location.hash.slice(1).split("/");
  history.replaceState(null, "", "pair.html");
  const button = document.querySelector("#confirm");
  const fail = () => {
    document.querySelector("#message").textContent = "Подключение истекло или Riff закрыт. Начните вход заново из приложения.";
    button.hidden = true;
  };
  if (fields.length !== 2 || !/^[0-9]{4,5}$/.test(fields[0]) || !/^[0-9a-f]{64}$/.test(fields[1])) {
    fail();
    return;
  }
  button.addEventListener("click", async event => {
    if (!event.isTrusted) return;
    button.disabled = true;
    button.textContent = "Подключаем…";
    try {
      const result = await chrome.runtime.sendMessage({type:"approved",port:Number(fields[0]),token:fields[1]});
      if (!result?.ok) fail();
    } catch { fail(); }
  },{once:true});
})();
