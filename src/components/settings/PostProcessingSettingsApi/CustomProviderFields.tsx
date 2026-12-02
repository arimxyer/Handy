import type { ReactNode } from "react";
import { useTranslation } from "react-i18next";
import type { PostProcessApiFormat } from "@/bindings";
import { useSettings } from "@/hooks/useSettings";
import { Dropdown } from "@/components/ui/Dropdown";
import { SettingContainer } from "@/components/ui/SettingContainer";
import { BaseUrlField } from "./BaseUrlField";

interface CustomProviderFieldsProps {
  providerId: string;
  baseUrl: string;
  onBaseUrlChange: (value: string) => void;
  isBaseUrlUpdating: boolean;
  compact?: boolean;
}

// Format and endpoint belong to the shared provider, not its context's model.
export const CustomProviderFields = ({
  providerId,
  baseUrl,
  onBaseUrlChange,
  isBaseUrlUpdating,
  compact = false,
}: CustomProviderFieldsProps) => {
  const { t } = useTranslation();
  const { getSetting, updatePostProcessApiFormat, isUpdating } = useSettings();
  const apiFormat =
    getSetting("post_process_providers")?.find(
      (provider) => provider.id === providerId,
    )?.api_format ?? "openai";

  const field = (name: "apiFormat" | "baseUrl", control: ReactNode) => {
    const title = t(`settings.postProcessing.api.${name}.title`);
    const description = t(`settings.postProcessing.api.${name}.description`);
    return compact ? (
      <div className="space-y-1" title={description}>
        <label className="text-xs font-semibold text-ink-2">{title}</label>
        {control}
      </div>
    ) : (
      <SettingContainer title={title} description={description} grouped>
        {control}
      </SettingContainer>
    );
  };

  return (
    <>
      {field(
        "apiFormat",
        <Dropdown
          options={[
            {
              value: "openai",
              label: t("settings.postProcessing.api.apiFormat.options.openai"),
            },
            {
              value: "anthropic",
              label: t(
                "settings.postProcessing.api.apiFormat.options.anthropic",
              ),
            },
          ]}
          selectedValue={apiFormat}
          onSelect={(value) => {
            if (value !== apiFormat) {
              void updatePostProcessApiFormat(
                providerId,
                value as PostProcessApiFormat,
              );
            }
          }}
          disabled={isUpdating(`post_process_api_format:${providerId}`)}
        />,
      )}
      {field(
        "baseUrl",
        <BaseUrlField
          value={baseUrl}
          onBlur={onBaseUrlChange}
          disabled={isBaseUrlUpdating}
          placeholder={t(
            apiFormat === "anthropic"
              ? "settings.postProcessing.api.baseUrl.placeholderAnthropic"
              : "settings.postProcessing.api.baseUrl.placeholder",
          )}
          className={compact ? "!min-w-0 w-full" : "min-w-[380px]"}
        />,
      )}
    </>
  );
};
