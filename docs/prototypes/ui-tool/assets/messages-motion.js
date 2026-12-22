let playbackTimer;

function previewCard(key) {
  const item = window.UI_CASES.find(entry => entry.key === key);
  return createSmsCard(item, "已手动关闭弹窗。").frame;
}

function resetStack(keys = ["sms-no-otp", "sms-long", "sms-otp"]) {
  clearTimeout(playbackTimer);
  for (const card of workArea.querySelectorAll(".sms-leaving")) card.remove();
  stack.replaceChildren(...keys.map(previewCard));
  motionStatus.textContent = "可播放示例，也可点击任意短信关闭。";
}

function playDismissal(position, message) {
  resetStack();
  const card = stack.children[position];
  motionStatus.textContent = position === 2 ? "最下方的弹窗即将超时。" : "即将关闭中间的弹窗。";
  playbackTimer = setTimeout(() => dismissCard(card, message), 1000);
}

document.querySelector("#play-extraction").onclick = () => {
  resetStack([]);
  const sample = window.UI_CASES.find(item => item.key === "sms-otp");
  const { frame, showResult } = createSmsCard({ ...sample, loading: true }, "已手动关闭弹窗。");
  showIncoming(frame);
  const timer = setTimeout(() => showResult(sample.otp), 1200);
  frame.addEventListener("dismiss", () => clearTimeout(timer));
  playbackTimer = timer;
};
document.querySelector("#play-new-message").onclick = () => {
  resetStack([]);
  motionStatus.textContent = "等待新短信。";
  playbackTimer = setTimeout(() => {
    showIncoming(previewCard("sms-otp"));
    motionStatus.textContent = "第一条短信在右下角弹出。";
    playbackTimer = setTimeout(() => {
      showIncoming(previewCard("sms-no-otp"));
      motionStatus.textContent = "第二条短信在第一条上方弹出。";
    }, 1000);
  }, 500);
};
document.querySelector("#play-timeout").onclick = () => playDismissal(2, "最下方的弹窗已超时。");
document.querySelector("#play-middle").onclick = () => playDismissal(1, "已关闭中间的弹窗。");
document.querySelector("#play-arrival").onclick = () => {
  resetStack();
  motionStatus.textContent = "即将收到一条新短信。";
  playbackTimer = setTimeout(() => {
    showIncoming(previewCard("sms-long-code"));
    motionStatus.textContent = "新短信出现在顶部，最早的一条因空间不足而关闭。";
  }, 1000);
};
document.querySelector("#reset-stack").onclick = () => resetStack();
resetStack();
