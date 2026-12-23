import { useEffect, useRef, useState } from "react";
import { useTranslations } from "use-intl";
import { actCloseBox, actRunTyped, onActBoxOpened } from "../lib/bridge";
import { isImeComposing } from "../lib/hotkey";

/** Type a task for Do instead of saying it (`act.rs`, opened from the menu). */
export default function ActBox() {
  const t = useTranslations("desktop.act.box");
  const input = useRef<HTMLInputElement | null>(null);
  const [task, setTask] = useState("");
  const [starting, setStarting] = useState(false);

  useEffect(() => {
    input.current?.focus();
    let off: (() => void) | undefined;
    let disposed = false;
    void onActBoxOpened(() => {
      setTask("");
      setStarting(false);
      input.current?.focus();
    }).then((stop) => {
      if (disposed) stop();
      else off = stop;
    });
    const focus = () => input.current?.focus();
    window.addEventListener("focus", focus);
    return () => {
      disposed = true;
      off?.();
      window.removeEventListener("focus", focus);
    };
  }, []);

  const run = () => {
    if (!task.trim() || starting) return;
    setStarting(true);
    // Rust puts the window away and shows why when it cannot start.
    void actRunTyped(task).finally(() => setStarting(false));
  };

  return (
    <main className="h-full w-full bg-transparent p-2">
      <div className="act-panel flex h-full flex-col justify-center gap-2 px-5">
        <input
          ref={input}
          autoFocus
          type="text"
          value={task}
          maxLength={2000}
          aria-label={t("label")}
          placeholder={t("placeholder")}
          onChange={(event) => setTask(event.target.value)}
          onKeyDown={(event) => {
            if (isImeComposing(event.nativeEvent)) return;
            if (event.key === "Enter") run();
            if (event.key === "Escape") void actCloseBox();
          }}
          className="act-input"
        />
        <span className="flex items-center gap-2 text-[11px] text-white/60">
          <span className="rounded-full bg-white/15 px-2 py-0.5 font-bold text-white">{t("beta")}</span>
          {starting ? t("starting") : t("hint")}
        </span>
      </div>
    </main>
  );
}
