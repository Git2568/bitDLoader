import { useLayoutEffect, useState } from "react";

export const FONT_SIZE_OPTIONS = [
  { value: "small", label: "小" },
  { value: "medium", label: "中" },
  { value: "large", label: "大" },
  { value: "extra-large", label: "特大" },
] as const;

export type FontSize = (typeof FONT_SIZE_OPTIONS)[number]["value"];

const FONT_SIZE_STORAGE_KEY = "bitdloader.ui.font-size";

function readFontSize(): FontSize {
  try {
    const saved = window.localStorage.getItem(FONT_SIZE_STORAGE_KEY);
    return FONT_SIZE_OPTIONS.find((option) => option.value === saved)?.value ?? "medium";
  } catch {
    return "medium";
  }
}

export function useFontSize() {
  const [fontSize, setFontSize] = useState<FontSize>(readFontSize);
  const [saveError, setSaveError] = useState("");

  useLayoutEffect(() => {
    document.documentElement.dataset.fontSize = fontSize;
  }, [fontSize]);

  function changeFontSize(value: FontSize) {
    setFontSize(value);
    try {
      window.localStorage.setItem(FONT_SIZE_STORAGE_KEY, value);
      setSaveError("");
    } catch {
      setSaveError("字号已应用，但暂时无法保存。下次打开应用时可能需要重新选择。");
    }
  }

  return { fontSize, changeFontSize, saveError };
}
