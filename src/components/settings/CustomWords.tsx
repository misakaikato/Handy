import React, { useEffect, useRef, useState } from "react";
import { open, save } from "@tauri-apps/plugin-dialog";
import { useTranslation } from "react-i18next";
import { commands, type WordlistPreview } from "@/bindings";
import { notify } from "@/stores/noticeStore";
import { useSettings } from "../../hooks/useSettings";
import { isComposingKeyEvent } from "../../lib/utils/keyboard";
import { Input } from "../ui/Input";
import { Button } from "../ui/Button";
import { SettingContainer } from "../ui/SettingContainer";
interface CustomWordsProps {
  descriptionMode?: "inline" | "tooltip";
  grouped?: boolean;
}

const normalizeCustomWord = (word: string) =>
  word
    .replace(/[<>"']/g, "")
    .replace(/\s+/g, " ")
    .trim();

const MAX_WORD_LENGTH = 50;
/** Show the filter box once the list grows beyond this many entries. */
const FILTER_THRESHOLD = 15;

interface ImportPreviewState {
  fileName: string;
  preview: WordlistPreview;
}

const RemoveIcon: React.FC = () => (
  <svg
    className="w-3 h-3"
    fill="none"
    stroke="currentColor"
    viewBox="0 0 24 24"
    aria-hidden="true"
  >
    <path
      strokeLinecap="round"
      strokeLinejoin="round"
      strokeWidth={2}
      d="M6 18L18 6M6 6l12 12"
    />
  </svg>
);

export const CustomWords: React.FC<CustomWordsProps> = React.memo(
  ({ descriptionMode = "tooltip", grouped = false }) => {
    const { t } = useTranslation();
    const { getSetting, updateSetting, isUpdating, refreshSettings } =
      useSettings();
    const [newWord, setNewWord] = useState("");
    const [filter, setFilter] = useState("");
    /** Index into `customWords` of the row being edited, if any. */
    const [editingIndex, setEditingIndex] = useState<number | null>(null);
    const [editDraft, setEditDraft] = useState("");
    /** Set when Escape cancelled the edit, so the follow-up blur is a no-op. */
    const editCancelledRef = useRef(false);
    const [importPreview, setImportPreview] =
      useState<ImportPreviewState | null>(null);
    const [importBusy, setImportBusy] = useState(false);
    const [learnedWords, setLearnedWords] = useState<Set<string>>(new Set());
    const customWords = getSetting("custom_words") || [];
    const normalizedWord = normalizeCustomWord(newWord);
    const wordsDisabled = isUpdating("custom_words");

    // The learned-words table is the source of truth for which entries were
    // auto-learned (a word is "learned" exactly when it has a non-undone
    // row); refresh whenever the word list changes shape.
    useEffect(() => {
      commands
        .getLearnedWordSet()
        .then((result) => {
          if (result.status === "ok") {
            setLearnedWords(new Set(result.data));
          }
        })
        .catch((error) =>
          console.error("Failed to load learned words:", error),
        );
    }, [customWords.length]);

    const handleAddWord = () => {
      if (normalizedWord && normalizedWord.length <= MAX_WORD_LENGTH) {
        if (customWords.includes(normalizedWord)) {
          notify({
            title: t("settings.advanced.customWords.duplicate", {
              word: normalizedWord,
            }),
          });
          return;
        }
        updateSetting("custom_words", [...customWords, normalizedWord]);
        setNewWord("");
      }
    };

    const handleRemoveWord = (wordToRemove: string) => {
      updateSetting(
        "custom_words",
        customWords.filter((word) => word !== wordToRemove),
      );
    };

    const handleKeyPress = (e: React.KeyboardEvent) => {
      if (isComposingKeyEvent(e.nativeEvent)) return;
      if (e.key === "Enter") {
        e.preventDefault();
        handleAddWord();
      }
    };

    const startEdit = (index: number) => {
      setEditingIndex(index);
      setEditDraft(customWords[index]);
    };

    const cancelEdit = () => {
      editCancelledRef.current = true;
      setEditingIndex(null);
      setEditDraft("");
    };

    const commitEdit = () => {
      if (editCancelledRef.current) {
        editCancelledRef.current = false;
        return;
      }
      if (editingIndex === null) {
        return;
      }
      const index = editingIndex;
      const next = normalizeCustomWord(editDraft);
      const current = customWords[index];
      setEditingIndex(null);
      setEditDraft("");
      if (!next || next === current) {
        return;
      }
      if (next.length > MAX_WORD_LENGTH) {
        notify({ title: t("settings.advanced.customWords.editTooLong") });
        return;
      }
      const duplicates = customWords.filter(
        (word, i) => i !== index && word === next,
      );
      if (duplicates.length > 0) {
        notify({
          title: t("settings.advanced.customWords.duplicate", { word: next }),
        });
        return;
      }
      const updated = [...customWords];
      updated[index] = next;
      updateSetting("custom_words", updated);
    };

    const handleEditKeyPress = (e: React.KeyboardEvent) => {
      if (e.key === "Enter") {
        e.preventDefault();
        commitEdit();
      } else if (e.key === "Escape") {
        e.preventDefault();
        cancelEdit();
      }
    };

    const trimmedFilter = filter.trim().toLowerCase();
    const visibleWords = trimmedFilter
      ? customWords.filter((word) => word.toLowerCase().includes(trimmedFilter))
      : customWords;

    const handleFilterChange = (next: string) => {
      // Commit a pending edit before rows can disappear under the filter.
      if (editingIndex !== null && next.trim() !== filter.trim()) {
        commitEdit();
      }
      setFilter(next);
    };

    const handleImport = async () => {
      let path: string | null = null;
      try {
        path = await open({
          multiple: false,
          directory: false,
          filters: [
            {
              name: "Word list",
              extensions: ["txt", "csv", "json"],
            },
          ],
        });
      } catch (error) {
        console.error("Import dialog failed:", error);
      }
      if (!path) return;

      const result = await commands.importWordlistPreview(path);
      if (result.status !== "ok") {
        notify({ title: t("settings.advanced.customWords.importError") });
        return;
      }
      if (result.data.words.length === 0) {
        notify({
          title: t("settings.advanced.customWords.importEmpty"),
          level: "info",
        });
        return;
      }
      const fileName = path.split(/[\\/]/).pop() ?? path;
      setImportPreview({ fileName, preview: result.data });
    };

    const handleApplyImport = async (replace: boolean) => {
      if (!importPreview) return;
      const { preview } = importPreview;
      setImportBusy(true);
      try {
        const result = await commands.applyWordlistImport(
          preview.words,
          replace,
        );
        if (result.status !== "ok") {
          throw new Error(String(result.error));
        }
        await refreshSettings();
        notify({
          title: t("settings.advanced.customWords.importSuccess", {
            count: replace ? preview.words.length : preview.new_count,
          }),
          level: "info",
        });
        setImportPreview(null);
      } catch (error) {
        console.error("Failed to apply import:", error);
        notify({ title: t("settings.advanced.customWords.importError") });
      } finally {
        setImportBusy(false);
      }
    };

    const handleExport = async (format: "txt" | "json") => {
      let path: string | null = null;
      try {
        path = await save({
          defaultPath: `handy-custom-words.${format}`,
          filters: [
            format === "json"
              ? { name: "JSON", extensions: ["json"] }
              : { name: "Text", extensions: ["txt"] },
          ],
        });
      } catch (error) {
        console.error("Export dialog failed:", error);
      }
      if (!path) return;

      const result = await commands.exportWordlist(path, format);
      if (result.status === "ok") {
        notify({
          title: t("settings.advanced.customWords.exportSuccess", {
            count: result.data,
          }),
          level: "info",
        });
      } else {
        notify({ title: t("settings.advanced.customWords.exportError") });
      }
    };

    return (
      <>
        <SettingContainer
          title={t("settings.advanced.customWords.title")}
          description={t("settings.advanced.customWords.description")}
          descriptionMode={descriptionMode}
          grouped={grouped}
        >
          <div className="flex items-center gap-2">
            <Input
              type="text"
              className="max-w-40"
              value={newWord}
              onChange={(e) => setNewWord(e.target.value)}
              onKeyDown={handleKeyPress}
              placeholder={t("settings.advanced.customWords.placeholder")}
              variant="compact"
              disabled={wordsDisabled}
            />
            <Button
              onClick={handleAddWord}
              disabled={
                !normalizedWord ||
                normalizedWord.length > MAX_WORD_LENGTH ||
                wordsDisabled
              }
              variant="primary"
              size="md"
            >
              {t("settings.advanced.customWords.add")}
            </Button>
          </div>
        </SettingContainer>
        <div
          className={`px-4 p-2 ${
            grouped ? "" : "rounded-lg border border-line"
          } flex flex-wrap items-center gap-2`}
        >
          <Button
            onClick={handleImport}
            disabled={importBusy || wordsDisabled}
            variant="secondary"
            size="sm"
          >
            {t("settings.advanced.customWords.import")}
          </Button>
          <Button
            onClick={() => handleExport("txt")}
            disabled={customWords.length === 0 || wordsDisabled}
            variant="secondary"
            size="sm"
          >
            {t("settings.advanced.customWords.exportTxt")}
          </Button>
          <Button
            onClick={() => handleExport("json")}
            disabled={customWords.length === 0 || wordsDisabled}
            variant="secondary"
            size="sm"
          >
            {t("settings.advanced.customWords.exportJson")}
          </Button>
        </div>
        {importPreview && (
          <div
            className={`px-4 p-3 ${
              grouped ? "" : "rounded-lg border border-line"
            } flex flex-col gap-3`}
          >
            <p className="text-sm">
              {t("settings.advanced.customWords.importSummary", {
                file: importPreview.fileName,
                total: importPreview.preview.words.length,
                new: importPreview.preview.new_count,
                duplicate:
                  importPreview.preview.words.length -
                  importPreview.preview.new_count,
              })}
            </p>
            <div className="flex flex-wrap gap-2">
              <Button
                onClick={() => handleApplyImport(false)}
                disabled={importBusy || wordsDisabled}
                variant="primary"
                size="sm"
              >
                {t("settings.advanced.customWords.importMerge")}
              </Button>
              <Button
                onClick={() => handleApplyImport(true)}
                disabled={importBusy || wordsDisabled}
                variant="secondary"
                size="sm"
              >
                {t("settings.advanced.customWords.importReplace")}
              </Button>
              <Button
                onClick={() => setImportPreview(null)}
                disabled={importBusy}
                variant="ghost"
                size="sm"
              >
                {t("settings.advanced.customWords.importCancel")}
              </Button>
            </div>
          </div>
        )}
        <div className={grouped ? "" : "rounded-lg border border-line"}>
          <div className="px-4 py-2 flex items-center justify-between gap-3">
            <p className="text-xs text-ink-3">
              {t("settings.advanced.customWords.count", {
                count: customWords.length,
              })}
            </p>
            {customWords.length > FILTER_THRESHOLD && (
              <Input
                type="text"
                className="max-w-40"
                value={filter}
                onChange={(e) => handleFilterChange(e.target.value)}
                placeholder={t(
                  "settings.advanced.customWords.filterPlaceholder",
                )}
                variant="compact"
                aria-label={t(
                  "settings.advanced.customWords.filterPlaceholder",
                )}
              />
            )}
          </div>
          {customWords.length === 0 ? (
            <p
              className={`px-4 pb-3 pt-1 text-sm text-text/50 ${
                grouped ? "border-t border-line" : ""
              }`}
            >
              {t("settings.advanced.customWords.empty")}
            </p>
          ) : (
            <div className="max-h-80 overflow-y-auto border-t border-line">
              <table className="w-full text-sm">
                <thead className="sticky top-0 bg-background z-10">
                  <tr className="text-xs text-ink-3">
                    <th className="text-start font-medium px-4 py-2 w-8">#</th>
                    <th className="text-start font-medium py-2 pr-4">
                      {t("settings.advanced.customWords.wordHeader")}
                    </th>
                    <th className="text-start font-medium py-2 pr-4 w-20">
                      {t("settings.advanced.customWords.sourceHeader")}
                    </th>
                    <th className="w-10 px-2" aria-label="actions" />
                  </tr>
                </thead>
                <tbody>
                  {visibleWords.length === 0 && (
                    <tr>
                      <td
                        colSpan={4}
                        className="px-4 py-3 text-sm text-text/50"
                      >
                        {t("settings.advanced.customWords.filterEmpty")}
                      </td>
                    </tr>
                  )}
                  {visibleWords.map((word) => {
                    const index = customWords.indexOf(word);
                    const editing = editingIndex === index;
                    return (
                      <tr
                        key={word}
                        className="border-t border-line hover:bg-wash"
                      >
                        <td className="px-4 py-1.5 text-ink-3 tabular-nums align-middle">
                          {index + 1}
                        </td>
                        <td className="py-1 pr-4 align-middle">
                          {editing ? (
                            <Input
                              type="text"
                              className="max-w-72"
                              value={editDraft}
                              autoFocus
                              onFocus={(e) => e.target.select()}
                              onChange={(e) => setEditDraft(e.target.value)}
                              onBlur={commitEdit}
                              onKeyDown={handleEditKeyPress}
                              disabled={wordsDisabled}
                              variant="compact"
                            />
                          ) : (
                            <button
                              type="button"
                              className="text-start rounded px-1.5 py-0.5 -mx-1.5 cursor-pointer hover:bg-logo-primary/10 focus:outline-none focus:bg-logo-primary/20 truncate max-w-72 inline-block"
                              onClick={() => startEdit(index)}
                              disabled={wordsDisabled}
                              title={t(
                                "settings.advanced.customWords.editHint",
                              )}
                              aria-label={t(
                                "settings.advanced.customWords.editHint",
                              )}
                            >
                              {word}
                            </button>
                          )}
                        </td>
                        <td className="py-1 pr-4 align-middle">
                          <span
                            className={`text-xs ${
                              learnedWords.has(word)
                                ? "text-logo-primary"
                                : "text-ink-3"
                            }`}
                          >
                            {learnedWords.has(word)
                              ? t("settings.advanced.customWords.sourceLearned")
                              : t("settings.advanced.customWords.sourceManual")}
                          </span>
                        </td>
                        <td className="px-2 py-1 text-center align-middle">
                          <Button
                            onClick={() => handleRemoveWord(word)}
                            disabled={wordsDisabled}
                            variant="ghost"
                            size="sm"
                            aria-label={t(
                              "settings.advanced.customWords.remove",
                              { word },
                            )}
                          >
                            <RemoveIcon />
                          </Button>
                        </td>
                      </tr>
                    );
                  })}
                </tbody>
              </table>
            </div>
          )}
        </div>
      </>
    );
  },
);
