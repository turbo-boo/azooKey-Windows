import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { toast } from "sonner";

export type UserDictionaryEntry = {
    reading: string;
    word: string;
};

// The converter server is told about a change after it was saved; when that
// fails, the backend says so here.
void listen<string>("settings-warning", (event) => toast(event.payload));

let pending: Promise<unknown> = Promise.resolve();

// Changes are sent one at a time, in the order they were made, so that a
// change that reaches the backend late cannot overwrite a later one (for
// example while typing into a field that is saved on every keystroke). A
// change is done once it is written to the file.
const save = <T>(command: string, args: Record<string, unknown>): Promise<T> => {
    const result = pending.then(() => invoke<T>(command, args));
    pending = result.catch(() => undefined);
    return result;
};

/** The settings as they are in the settings file now. */
export const loadConfig = () => invoke<any>("get_config");

/**
 * Saves only the settings in `patch` (a JSON merge patch: nested objects
 * change only the keys they contain), keeping every other setting as it is in
 * the file, including changes made by other settings windows. Resolves to all
 * saved settings.
 */
export const updateConfig = (patch: Record<string, unknown>) =>
    save<any>("update_config", { patch });

export const addDictionaryEntries = (entries: UserDictionaryEntry[]) =>
    save<{ entries: UserDictionaryEntry[]; added: number }>("add_dictionary_entries", {
        entries,
    });

export const removeDictionaryEntry = (entry: UserDictionaryEntry) =>
    save<UserDictionaryEntry[]>("remove_dictionary_entry", { entry });

/**
 * The form after `submitted` was saved as `saved`: the fields edited since the
 * save started keep their new values, the others show what was saved.
 */
export const afterSave = <T extends Record<string, unknown>>(
    current: T,
    submitted: T,
    saved: T,
): T =>
    Object.fromEntries(
        Object.entries(saved).map(([key, value]) => [
            key,
            current[key] !== submitted[key] ? current[key] : value,
        ]),
    ) as T;

/**
 * The fields of a form that the user changed since it was loaded. Saving only
 * these keeps the fields that another window changed in the meantime.
 */
export const changedFields = <T extends Record<string, unknown>>(
    loaded: T,
    edited: T,
): Partial<T> =>
    Object.fromEntries(
        Object.entries(edited).filter(([key, value]) => loaded[key] !== value),
    ) as Partial<T>;
