const stack = document.querySelector("#sms-stack");
const workArea = stack.parentElement;
const motionStatus = document.querySelector("#motion-status");
const reducedMotion = matchMedia("(prefers-reduced-motion: reduce)");

function createSmsCard(item, message) {
  const frame = document.createElement("article");
  const content = document.createElement("div");
  const image = document.createElement("img");
  frame.className = "native-frame";
  image.alt = item.title ?? "鹊信";
  content.append(image);
  frame.append(content);
  const showResult = renderSmsPopup(frame, content, item, () => dismissCard(frame, message));
  return { frame, showResult };
}

function playMotion(frame, keyframes, duration) {
  return frame.animate(keyframes, {
    duration: reducedMotion.matches || workArea.classList.contains("still") ? 0 : duration,
    easing: "ease-out",
  });
}

function slideStack(update) {
  const oldRects = new Map(Array.from(stack.children, card => [card, card.getBoundingClientRect()]));
  for (const card of oldRects.keys()) {
    for (const animation of card.getAnimations()) animation.cancel();
  }
  update(oldRects);
  for (const card of stack.children) {
    const old = oldRects.get(card);
    if (!old) {
      playMotion(card, [{ opacity: 0, transform: "translateX(12px)" }, { opacity: 1, transform: "none" }], 180);
      continue;
    }
    const offset = old.top - card.getBoundingClientRect().top;
    if (offset) playMotion(card, [{ transform: `translateY(${offset}px)` }, { transform: "none" }], 220);
  }
}

function fadeOut(card, rect) {
  const area = workArea.getBoundingClientRect();
  card.dispatchEvent(new Event("dismiss"));
  card.classList.add("sms-leaving");
  card.inert = true;
  card.style.left = `${rect.left - area.left}px`;
  card.style.top = `${rect.top - area.top}px`;
  workArea.append(card);
  playMotion(card, [{ opacity: 1, transform: "none" }, { opacity: 0, transform: "translateX(12px)" }], 180)
    .onfinish = () => card.remove();
}

function dismissCard(card, message) {
  if (card.parentElement !== stack) return;
  slideStack(oldRects => fadeOut(card, oldRects.get(card)));
  if (message) motionStatus.textContent = message;
}

function overflows() {
  return stack.childElementCount > 5 ||
    (stack.childElementCount > 1 && stack.offsetHeight > workArea.clientHeight - 24);
}

function fitStack(oldRects) {
  while (overflows()) {
    const oldest = stack.lastElementChild;
    fadeOut(oldest, oldRects.get(oldest));
  }
}

function showIncoming(card) {
  slideStack(oldRects => {
    stack.prepend(card);
    fitStack(oldRects);
  });
}

// A code can arrive after the stack has already filled the work area.
new ResizeObserver(() => {
  if (overflows()) slideStack(fitStack);
}).observe(stack);
