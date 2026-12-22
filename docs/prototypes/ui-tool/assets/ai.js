const byId = id => document.getElementById(id);
const settings = byId("settings");
const enabled = byId("enabled");
const source = byId("source");
const form = byId("custom");
const endpoint = byId("endpoint");
const model = byId("model");
const apiKey = byId("key");
const effort = byId("effort");
const feedback = byId("feedback");
const saveFailure = "保存失败，请重试。";
let saved;
let reuseKey = false;
let keyOrigin;

function canExtract() {
  return enabled.checked && (source.value === "builtin" || Boolean(saved));
}

function updateStatus() {
  let status = "已关闭";
  if (enabled.checked) status = canExtract() ? source.selectedOptions[0].text : "自定义待配置";
  byId("open-ai").querySelector("span").textContent = status;
  motionStatus.textContent = canExtract()
    ? status + " · 接收测试短信，点击弹窗关闭。"
    : status + " · 新短信只显示原文。";
}

function displaySettings(general = false) {
  if (general) restore();
  byId("general").hidden = !general;
  byId("options").hidden = general;
  settings.querySelector("h2").textContent = general ? "设置" : "AI 提取验证码";
  const back = byId("back");
  back.setAttribute("aria-label", general ? "返回主窗口" : "返回设置");
  const main = new URL("main.html", location.href);
  main.searchParams.set("state", new URLSearchParams(location.search).get("from") ?? "main-ready");
  back.href = general ? main.href : "settings.html";
  back.onclick = general ? null : event => {
    event.preventDefault();
    displaySettings(true);
  };
  byId("scroll").scrollTop = 0;
  updateOptions();
}

byId("open-ai").onclick = () => displaySettings();

function updateOptions() {
  byId("providers").hidden = !enabled.checked;
  form.hidden = !enabled.checked || source.value !== "custom";
  byId("edit-tools").hidden = byId("options").hidden;
  byId("example").hidden = form.hidden;
  updateStatus();
}

function endpointOrigin(value) {
  if (!/^https?:\/\//i.test(value)) return;
  try {
    const { protocol, hostname, origin } = new URL(value);
    if (protocol === "https:" || hostname === "localhost" || hostname === "[::1]" ||
        /^127(?:\.\d+){3}$/.test(hostname)) return origin;
  } catch {
    return;
  }
}

function report(message, error = false) {
  feedback.textContent = message;
  feedback.classList.toggle("error", error);
}

function saveCustom() {
  const address = endpoint.value.trim();
  const origin = endpointOrigin(address);
  if (origin !== keyOrigin && (keyOrigin || saved)) {
    reuseKey = Boolean(saved && origin === endpointOrigin(saved.endpoint));
    apiKey.value = "";
    apiKey.placeholder = "输入密钥";
    if (reuseKey) maskKey();
  }
  keyOrigin = origin;
  const fields = [
    [endpoint, origin, "请用 HTTPS 地址，本机回环地址可用 HTTP。"],
    [model, model.value.trim(), "请输入模型名称。"],
    [apiKey, reuseKey || apiKey.value.trim(), "请输入 API Key。"],
  ];
  let error = "";
  for (const [input, valid, message] of fields) {
    const invalid = !valid && (saved || input.value || input.dataset.touched);
    input.setAttribute("aria-invalid", Boolean(invalid));
    if (invalid && !error) error = message;
  }
  if (error) return report(error, true);
  if (fields.some(([, valid]) => !valid)) return report("请填写兼容 OpenAI 的接口信息。");
  const candidate = {
    endpoint: address,
    model: model.value.trim(),
    key: reuseKey ? saved.key : apiKey.value,
    effort: effort.value,
  };
  if (saved && Object.keys(candidate).every(key => candidate[key] === saved[key])) return report("");
  if (byId("fail-save").checked) return report(saveFailure, true);
  saved = candidate;
  maskKey();
  report("");
  updateStatus();
}

function maskKey() {
  apiKey.type = "password";
  if (reuseKey) apiKey.value = "";
  apiKey.placeholder = reuseKey ? "••••••••" : "输入密钥";
  byId("reveal").textContent = "显示";
}

function restore() {
  endpoint.value = saved?.endpoint ?? "";
  model.value = saved?.model ?? "";
  effort.value = saved?.effort ?? "";
  keyOrigin = saved && endpointOrigin(saved.endpoint);
  reuseKey = Boolean(saved);
  apiKey.value = "";
  maskKey();
  for (const input of form.querySelectorAll("input")) {
    delete input.dataset.touched;
    input.removeAttribute("aria-invalid");
  }
  report(saved ? "" : "请填写兼容 OpenAI 的接口信息。");
}

byId("reveal").onclick = () => {
  if (apiKey.type === "text") return maskKey();
  if (reuseKey) apiKey.value = saved.key;
  apiKey.type = "text";
  byId("reveal").textContent = "隐藏";
};

function editCustom(event) {
  if (event.isComposing) return;
  if (event.target === apiKey) {
    reuseKey = false;
    apiKey.placeholder = "输入密钥";
  }
  event.target.dataset.touched = "true";
  saveCustom();
}
form.oninput = editCustom;
form.addEventListener("compositionend", editCustom);
byId("example").onclick = () => {
  endpoint.value = "https://api.example.com/v1";
  keyOrigin = endpointOrigin(endpoint.value);
  model.value = "demo-chat";
  reuseKey = false;
  apiKey.value = "demo-key";
  effort.value = "low";
  saveCustom();
};
source.onchange = enabled.onchange = event => {
  const failed = byId("fail-save").checked;
  byId(event.target.id + "-error").textContent = failed ? saveFailure : "";
  if (!failed) restore();
  if (!enabled.checked) {
    for (const card of stack.children) card.dispatchEvent(new Event("cancel-extraction"));
  }
  updateOptions();
};

const fixture = key => window.UI_CASES.find(item => item.key === key);
const samples = {
  otp: { sms: fixture("sms-otp").sms, code: fixture("sms-otp").otp, delay: 2100 },
  order: { sms: "【鹊信】订单 12345678 已送达前台。", delay: 1400, device: 1 },
  miss: { sms: fixture("sms-no-otp").sms },
  timeout: { sms: "【鹊信】登录验证码为 6072，请勿转发。", delay: 3000 },
  long: { sms: fixture("sms-long").sms, code: fixture("sms-long").otp, delay: 2100 },
  second: { sms: "G-038271 is your Google verification code.", code: "038271", delay: 900, device: 1 },
};

function receive(sample) {
  const item = { ...sample, loading: canExtract() && Boolean(sample.delay) };
  const { frame, showResult } = createSmsCard(item);
  const seconds = Number(sessionStorage.getItem("pin-glide-preview-popup-duration") || 30);
  // shortcut: browser timers cover about 24 days, chain timers for longer live previews.
  if (seconds <= 2147483) {
    const expiry = setTimeout(() => dismissCard(frame), seconds * 1000);
    frame.addEventListener("dismiss", () => clearTimeout(expiry));
  }

  if (item.loading) {
    const result = setTimeout(() => {
      frame.removeEventListener("cancel-extraction", cancel);
      showResult(sample.code);
    }, sample.delay);
    function cancel() {
      clearTimeout(result);
      showResult();
    }
    frame.addEventListener("cancel-extraction", cancel, { once: true });
    frame.addEventListener("dismiss", () => clearTimeout(result));
  }
  showIncoming(frame);
}

byId("send").onclick = () => receive(samples[byId("sample").value]);
byId("batch").onclick = () => {
  receive(samples.otp);
  receive(samples.order);
  receive(samples.second);
};
byId("clear").onclick = () => {
  for (const card of stack.children) card.dispatchEvent(new Event("dismiss"));
  stack.replaceChildren();
};
byId("reduce").checked = reducedMotion.matches;
byId("reduce").onchange = event => workArea.classList.toggle("still", event.target.checked);
displaySettings();
receive(samples.otp);
