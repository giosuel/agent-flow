// Settings: turn push notifications on for this device.
"use strict";

function urlB64ToBytes(s) {
  const pad = "=".repeat((4 - (s.length % 4)) % 4);
  const bin = atob(s.replace(/-/g, "+").replace(/_/g, "/") + pad);
  return Uint8Array.from(bin, (c) => c.charCodeAt(0));
}

function deviceName() {
  const ua = navigator.userAgent;
  if (/iPhone/.test(ua)) return "iPhone";
  if (/iPad/.test(ua)) return "iPad";
  if (/Android/.test(ua)) return "Android";
  const browser = /Firefox\//.test(ua) ? "Firefox" : /Edg\//.test(ua) ? "Edge" : /Chrome\//.test(ua) ? "Chrome" : /Safari\//.test(ua) ? "Safari" : "Browser";
  const os = /Mac OS X/.test(ua) ? "macOS" : /Windows/.test(ua) ? "Windows" : /Linux/.test(ua) ? "Linux" : "";
  return os ? `${browser} on ${os}` : browser;
}

async function post(url, body) {
  const res = await fetch(url, {
    method: "POST",
    credentials: "same-origin",
    headers: { "Content-Type": "application/json", Accept: "application/json" },
    body: JSON.stringify(body),
  });
  const data = await res.json().catch(() => ({}));
  if (!res.ok) throw new Error(data.error || res.statusText);
  return data;
}

async function turnOn(button, status) {
  // A notice in the library's look: its tone's icon and the text.
  const say = (t, kind) => {
    const name = kind === "ok" ? "check" : kind === "warn" || kind === "bad" ? "alert" : "info";
    status.innerHTML = `<svg class="i" aria-hidden="true"><use href="#i-${name}"/></svg><span></span>`;
    status.querySelector("span").textContent = t;
    status.className = "notice" + (kind ? " " + kind : "");
    status.hidden = !t;
  };
  if (!("serviceWorker" in navigator) || !("PushManager" in window)) {
    window.afDialog({
      title: "Notifications aren't available here",
      text: /iPhone|iPad/.test(navigator.userAgent)
        ? "On iPhone, add AgentFlow to your Home Screen first (Share, then Add to Home Screen), open it from there and turn them on again."
        : "This browser can't receive push notifications.",
    });
    return;
  }
  button.disabled = true;
  try {
    const permission = await Notification.requestPermission();
    if (permission !== "granted") {
      button.disabled = false;
      await window.afDialog({
        title: "Notifications are blocked",
        text: "This browser doesn't allow them for AgentFlow. Allow notifications for this site in its settings, then turn them on again.",
      });
      return;
    }
    const reg = await navigator.serviceWorker.register("/sw.js");
    await navigator.serviceWorker.ready;
    let sub = await reg.pushManager.getSubscription();
    if (!sub) {
      sub = await reg.pushManager.subscribe({ userVisibleOnly: true, applicationServerKey: urlB64ToBytes(button.dataset.key) });
    }
    await post("/settings/push/subscribe", { subscription: sub.toJSON(), device: deviceName() });
    window.location.reload();
  } catch (e) {
    say("Couldn't turn notifications on: " + e.message, "bad");
    button.disabled = false;
  }
}

// Delegated, so the button works in the Settings dialog too.
document.addEventListener("click", (e) => {
  const button = e.target.closest("#push-on");
  if (button) turnOn(button, document.getElementById("push-status"));
});

// External APIs: a known service fills in the add form; the header's or parameter's name shows only
// where the key needs one; and the form says what an agent will call.
function apiForm(form) {
  const how = form.querySelector("[data-key-in]");
  const name = form.querySelector("[data-key-name]");
  if (how && name) {
    name.hidden = how.value === "bearer";
    name.querySelector("span").textContent = how.value === "query" ? "Parameter" : "Header";
    name.querySelector("input").required = how.value !== "bearer";
  }
  const route = form.querySelector("[data-api-route]");
  if (route) {
    const f = form.elements;
    route.querySelector('[data-r="name"]').textContent = f.name.value.trim();
    route.querySelector('[data-r="base"]').textContent = f.base_url.value.trim().replace(/\/+$/, "");
    route.hidden = !f.name.value.trim() || !f.base_url.value.trim();
  }
}
document.addEventListener("click", (e) => {
  const b = e.target.closest("[data-preset]");
  const form = b && b.closest("form");
  if (!form) return;
  for (const x of form.querySelectorAll("[data-preset]")) x.setAttribute("aria-pressed", x === b ? "true" : "false");
  const f = form.elements;
  f.title.value = b.dataset.title;
  f.name.value = b.dataset.preset;
  f.base_url.value = b.dataset.base;
  f.key_in.value = b.dataset.in;
  f.key_name.value = b.dataset.key;
  apiForm(form);
  (b.dataset.preset ? f.key : f.name).focus();
});
for (const type of ["input", "change"]) {
  document.addEventListener(type, (e) => {
    const form = e.target.closest && e.target.closest('form[action^="/settings/apis"]');
    if (form) apiForm(form);
  });
}

document.addEventListener("DOMContentLoaded", () => {
  // Register the worker on every visit so the app keeps receiving pushes after updates.
  if ("serviceWorker" in navigator) navigator.serviceWorker.register("/sw.js").catch(() => {});
});
