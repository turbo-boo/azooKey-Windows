import { Textarea } from "@/components/ui/textarea";
import { Input } from "@/components/ui/input";
import { Button } from "@/components/ui/button";
import { open } from "@tauri-apps/plugin-dialog";
import { Switch } from "@/components/ui/switch";
import { Bot, User, Cpu, BrainCircuit, FolderOpen, Boxes } from "lucide-react";
import {
    Select,
    SelectContent,
    SelectItem,
    SelectTrigger,
    SelectValue,
} from "@/components/ui/select"
import { useEffect, useState } from "react";
import { toast } from "sonner"
import { invoke } from '@tauri-apps/api/core';
import { updateConfig as saveConfig } from "@/lib/config";
import { useLoadedConfig } from "@/components/config-gate";
import {
    Tooltip,
    TooltipContent,
    TooltipProvider,
    TooltipTrigger,
} from "@/components/ui/tooltip"

const ToolTipSelectItem = ({
    name,
    value,
    disabled,
    tooltip
}: {
    name: string;
    value: string;
    disabled: boolean;
    tooltip: string;
}) => {
    return (
        <TooltipProvider>
            <Tooltip>
                <TooltipTrigger>
                    <SelectItem value={value} disabled={disabled}>
                        {name}
                    </SelectItem>
                </TooltipTrigger>
                {disabled && <TooltipContent side="left">
                    {tooltip}
                </TooltipContent>}
            </Tooltip>
        </TooltipProvider>
    )
}

const defaultModel = "zenz-v3.5-xsmall";

type Measurement = { model: string; cpu_us: number; vulkan_us: number | null };

function measurementText(result: Measurement) {
    const cpu = `CPU ${(result.cpu_us / 1000).toFixed(2)}ms`;
    const gpu = result.vulkan_us;
    if (!gpu) return `${cpu}。Vulkanを計測できなかったため、CPUを使用します。`;
    return `${cpu} / Vulkan ${(gpu / 1000).toFixed(2)}ms。${gpu < result.cpu_us ? "Vulkan" : "CPU"}を使用します。`;
}

export const Zenzai = () => {
    const [value, setValue] = useState({
        enable: false,
        profile: "",
        model: defaultModel,
        backend: "",
        measurement: null as Measurement | null,
    });
    const [measuring, setMeasuring] = useState(false);

    const [capability, setCapability] = useState({
        cpu: true,
        vulkan: false,
    });

    const [personalization, setPersonalization] = useState({
        enabled: false,
        tuner_directory: "",
        alpha: 0.5,
    });

    const data = useLoadedConfig();
    useEffect(() => {
        const zenzai = data.zenzai;
        setValue({
            enable: zenzai.enable,
            profile: zenzai.profile,
            model: zenzai.model ?? defaultModel,
            backend: zenzai.backend,
            measurement: zenzai.measurement ?? null,
        });
        setPersonalization({
            enabled: data.personalization?.enabled ?? false,
            tuner_directory: data.personalization?.tuner_directory ?? "",
            alpha: data.personalization?.alpha ?? 0.5,
        });
    }, [data]);

    useEffect(() => {
        invoke("check_capability").then((capability: any) => {
            setCapability({
                cpu: capability["cpu"],
                vulkan: capability["vulkan"],
            });
        })
    }, []);

    const updateConfig = async (patch: Record<string, unknown>) => {
        try {
            return await saveConfig(patch);
        } catch (error) {
            toast("設定の更新に失敗しました", { description: String(error) });
            return null;
        }
    };

    const handleZenzaiChange = async () => {
        const data = await updateConfig({ zenzai: { enable: !value.enable } });

        if (data) {
            setValue((prev) => ({ ...prev, enable: data.zenzai.enable }));
        }
    };

    const handleProfileChange = (event: React.ChangeEvent<HTMLTextAreaElement>) => {
        const newProfile = event.target.value;
        setValue((prev) => ({ ...prev, profile: newProfile }));
        
        updateConfig({ zenzai: { profile: newProfile } });
    };

    const chooseTunerDirectory = async () => {
        const path = await open({ directory: true, multiple: false });
        if (typeof path !== "string") return;

        try {
            await invoke("validate_tuner_model", { path });
            const data = await updateConfig({ personalization: { tuner_directory: path } });
            if (data) {
                setPersonalization((prev) => ({ ...prev, tuner_directory: path }));
                toast("Tunerモデルを確認しました");
            }
        } catch (error) {
            toast("Tunerモデルを利用できません", { description: String(error) });
        }
    };

    const setPersonalizationEnabled = async (enabled: boolean) => {
        if (enabled && !personalization.tuner_directory) {
            toast("先にTunerモデルのフォルダーを指定してください");
            return;
        }
        if (enabled) {
            try {
                await invoke("validate_tuner_model", { path: personalization.tuner_directory });
            } catch (error) {
                toast("Tunerモデルを利用できません", { description: String(error) });
                return;
            }
        }

        const data = await updateConfig({ personalization: { enabled } });
        if (data) setPersonalization((prev) => ({ ...prev, enabled }));
    };

    const setPersonalizationAlpha = async (alpha: number) => {
        const normalized = Math.min(1, Math.max(0, alpha));
        setPersonalization((prev) => ({ ...prev, alpha: normalized }));
        await updateConfig({ personalization: { alpha: normalized } });
    };

    const selectBackend = async (backend: string, model = value.model) => {
        if (measuring) return;
        setMeasuring(backend === "auto");
        try {
            const measurement = backend === "auto"
                ? await invoke<Measurement>("benchmark_backend", { model })
                : null;
            const saved = await updateConfig({ zenzai: {
                backend, measurement, ...(model !== value.model && { model }),
            } });
            if (!saved) return;
            setValue(prev => ({
                ...prev,
                model: saved.zenzai.model,
                backend: saved.zenzai.backend,
                measurement: saved.zenzai.measurement ?? null,
            }));
        } catch (error) {
            toast("計測に失敗したため、設定を変更しませんでした", { description: String(error) });
        } finally {
            setMeasuring(false);
        }
    };

    const handleModelChange = async (model: string) => {
        if (value.backend === "auto") return selectBackend("auto", model);
        const saved = await updateConfig({ zenzai: { model } });
        if (saved) setValue(prev => ({ ...prev, model: saved.zenzai.model }));
    };

    return (
        <div className="space-y-8">
            <section className="space-y-2">
                <h1 className="text-sm font-bold text-foreground">Zenzai</h1>
                <div className="flex items-center space-x-4 rounded-md border p-4">
                    <Bot />
                    <div className="flex-1 space-y-1">
                        <p className="text-sm font-medium leading-none">
                            Zenzaiを有効化
                        </p>
                        <p className="text-xs text-muted-foreground">
                            Zenzaiを有効にして、変換精度を向上させます
                        </p>
                    </div>
                    <Switch disabled={measuring} checked={value.enable} onCheckedChange={handleZenzaiChange} />
                </div>
                <div className="flex flex-wrap items-center gap-4 rounded-md border p-4">
                    <Boxes />
                    <div className="min-w-40 flex-1 space-y-1">
                        <p id="zenzai-model" className="text-sm font-medium">変換モデル</p>
                        <p className="text-xs text-muted-foreground">
                            {value.model === "nagamochi-v1-stage2"
                                ? "長い文脈を利用します。学習設定に応じて、候補の訂正履歴も利用します。"
                                : value.model === "zenz-v3.5-xsmall"
                                    ? "HC4方式の軽量モデルです。"
                                    : "CPU負荷を抑えるにはzenz-v3.2-xsmallをお試しください。"}
                            変更は次の変換から反映されます。
                        </p>
                    </div>
                    <Select disabled={!value.enable || measuring} value={value.model} onValueChange={handleModelChange}>
                        <SelectTrigger aria-labelledby="zenzai-model" className="w-56">
                            <SelectValue />
                        </SelectTrigger>
                        <SelectContent>
                            <SelectItem value={defaultModel}>zenz-v3.5-xsmall（既定）</SelectItem>
                            <SelectItem value="zenz-v3.2-small">zenz-v3.2-small</SelectItem>
                            <SelectItem value="zenz-v3.2-xsmall">zenz-v3.2-xsmall（軽量）</SelectItem>
                            <SelectItem value="nagamochi-v1-stage2">Nagamochi v1 Stage 2</SelectItem>
                        </SelectContent>
                    </Select>
                </div>
                <div className="space-y-4 rounded-md border p-4">
                    <div className="flex items-center space-x-4 ">
                        <User />
                        <div className="flex-1 space-y-1">
                            <p className="text-sm font-medium leading-none">
                                変換プロファイル
                            </p>
                            <p className="text-xs text-muted-foreground">
                                Zenzaiで利用されるユーザー情報を設定します
                            </p>
                        </div>
                    </div>
                    <Textarea placeholder="例）山田太郎、数学科の学生。" value={value.profile} disabled={!value.enable} onChange={handleProfileChange} />
                </div>
                <div className="space-y-4 rounded-md border p-4">
                    <div className="flex items-center gap-4">
                        <BrainCircuit />
                        <div className="flex-1">
                            <p className="text-sm font-medium">個人最適化システム</p>
                            <p className="text-xs text-muted-foreground">
                                Tunerが生成した original_*.marisa と lm_*.marisa をZenzaiに読み込みます
                            </p>
                        </div>
                        <Switch
                            checked={personalization.enabled}
                            onCheckedChange={setPersonalizationEnabled}
                            disabled={!value.enable}
                        />
                    </div>
                    <div className="flex items-center gap-2">
                        <Input
                            value={personalization.tuner_directory}
                            readOnly
                            placeholder="Tunerのp13n_v1フォルダー"
                            className="flex-1"
                        />
                        <Button type="button" variant="secondary" onClick={chooseTunerDirectory}>
                            <FolderOpen />
                            選択
                        </Button>
                    </div>
                    <div className="flex items-center gap-4">
                        <span className="text-xs text-muted-foreground">適用強度</span>
                        <input
                            type="range"
                            min="0"
                            max="1"
                            step="0.05"
                            value={personalization.alpha}
                            onChange={(event) => setPersonalizationAlpha(Number(event.target.value))}
                            disabled={!personalization.enabled}
                            className="flex-1"
                        />
                        <span className="w-10 text-right text-xs">{personalization.alpha.toFixed(2)}</span>
                    </div>
                </div>

                <div className="flex items-center space-x-4 rounded-md border p-4">
                    <Cpu />
                    <div className="flex-1 space-y-1">
                        <p id="zenzai-backend" className="text-sm font-medium leading-none">
                            バックエンド
                        </p>
                        <p role="status" className="text-xs text-muted-foreground">
                            {measuring ? "CPUとVulkanの推論時間を計測しています…"
                                : value.backend === "auto" && value.measurement?.model === value.model
                                    ? measurementText(value.measurement)
                                    : "「自動」を選ぶと、現在のモデルでCPUとVulkanを計測し、速い方を選びます。"}
                        </p>
                        <p className="text-xs text-muted-foreground">バックエンドの変更はPCの再起動後に反映されます。</p>
                    </div>
                    <Select disabled={!value.enable || measuring} value={value.backend} onValueChange={selectBackend}>
                        <SelectTrigger aria-labelledby="zenzai-backend" className="w-48">
                            <SelectValue placeholder="バックエンドを選択" />
                        </SelectTrigger>
                        <SelectContent className="flex flex-col">
                            <SelectItem value="auto" {...(value.backend === "auto" && {
                                onPointerUp: e => { if (e.pointerType === "mouse" && e.button === 0) void selectBackend("auto"); },
                                onClick: () => void selectBackend("auto"),
                                onKeyDown: e => { if (e.key === "Enter" || e.key === " ") void selectBackend("auto"); },
                            })}>自動</SelectItem>
                            <ToolTipSelectItem name="CPU" value="cpu" disabled={!capability.cpu} tooltip="" />
                            <ToolTipSelectItem name="Vulkan" value="vulkan" disabled={!capability.vulkan} tooltip="お使いのPCはVulkanに対応していません" />
                        </SelectContent>
                    </Select>
                </div>
            </section>
        </div>
    )
}