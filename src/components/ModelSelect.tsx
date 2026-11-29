import React from "react";
import { cn } from "@/lib/utils";
import { MODEL_OPTIONS } from "@/lib/models";

/** RatKnight fork: model choice buttons used by the agent screens. */
export const ModelSelect: React.FC<{
  value: string;
  onChange: (id: string) => void;
  disabled?: boolean;
}> = ({ value, onChange, disabled }) => (
  <div className="flex flex-wrap gap-2">
    {MODEL_OPTIONS.map((m) => (
      <button
        key={m.id}
        type="button"
        onClick={() => onChange(m.id)}
        disabled={disabled}
        aria-pressed={value === m.id}
        className={cn(
          "flex-1 min-w-[9rem] px-3 py-2 rounded-md border text-left transition-colors",
          value === m.id
            ? "border-primary bg-primary/10 text-primary"
            : "border-border hover:border-primary/50 hover:bg-accent",
          disabled && "opacity-50 cursor-not-allowed"
        )}
      >
        <div className="text-body-small font-medium">{m.name}</div>
        <div className="text-caption text-muted-foreground">{m.description}</div>
      </button>
    ))}
  </div>
);
