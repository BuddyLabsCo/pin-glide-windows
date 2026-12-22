function renderSmsPopup(frame, content, { sms, otp, device = 0, loading }, onDismiss) {
  const dismiss = onDismiss ?? (() => {
    if (!frame.isConnected) return;
    frame.remove();
    state.selectedIndex = -1;
    state.focus();
  });
  content.classList.add("sms-popup");
  frame.onclick = dismiss;
  frame.onkeydown = event => {
    if (event.key === "Escape") dismiss();
  };

  const header = document.createElement("div");
  header.className = "sms-header";
  const logo = content.querySelector("img");
  logo.src = "../../../crates/windows-app/ui/assets/app-icon.png";
  logo.setAttribute("aria-hidden", "true");
  const action = document.createElement("div");
  action.className = "sms-action";
  action.setAttribute("aria-live", "polite");
  header.append(logo, "鹊信");
  content.append(header, action);

  const body = document.createElement("div");
  body.className = "sms-body";
  body.tabIndex = 0;
  body.setAttribute("role", "region");
  body.setAttribute("aria-label", "短信正文");
  body.textContent = sms;

  const source = document.createElement("div");
  source.className = "sms-device-name";
  source.textContent = source.title = savedNames[device] ?? defaultNames[device];
  content.append(body, source);

  function showResult(code) {
    const status = header.querySelector(".sms-loading");
    if (!code) {
      status?.remove();
      return;
    }
    const value = document.createElement("strong");
    value.className = "sms-code";
    value.textContent = code;
    const copy = document.createElement("button");
    copy.type = "button";
    copy.className = "sms-copy";
    copy.textContent = "复制验证码";
    copy.onclick = event => {
      event.stopPropagation();
      navigator.clipboard?.writeText(code).catch(() => {});
      dismiss();
    };
    action.append(value, copy);
    if (!status) return;
    if (frame.closest(".still") || matchMedia("(prefers-reduced-motion: reduce)").matches) {
      status.remove();
      return;
    }

    status.setAttribute("aria-hidden", "true");
    status.animate([{ opacity: 1 }, { opacity: 0, transform: "translateY(-4px)" }],
      { duration: 110, easing: "ease-out", fill: "forwards" }).onfinish = () => status.remove();

    // Grow upward from the anchored stack, including the gap above the new row.
    const reveal = { easing: "cubic-bezier(.22, 1, .36, 1)", fill: "backwards" };
    action.animate([{ height: "0px", marginTop: "-8px" }, { height: "36px", marginTop: "0px" }],
      { ...reveal, duration: 300, delay: 40 });
    value.animate([
      { opacity: 0, transform: "translateY(5px)", color: "#008675" },
      { opacity: 1, transform: "none", color: "#25322e" },
    ], { ...reveal, duration: 280, delay: 80 });
    copy.animate([{ opacity: 0, transform: "translateX(8px)" }, { opacity: 1, transform: "none" }],
      { ...reveal, duration: 220, delay: 150 });
  }
  if (loading) {
    const status = document.createElement("span");
    status.className = "sms-loading";
    status.textContent = "正在提取验证码";
    status.setAttribute("role", "status");
    header.append(status);
  } else {
    showResult(otp);
  }
  return showResult;
}
