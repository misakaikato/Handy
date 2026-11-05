import React from "react";

export const StatCard: React.FC<{
  label: string;
  value: string;
}> = ({ label, value }) => (
  <div className="flex-1 min-w-28 px-4 py-3 flex flex-col gap-1">
    <p className="text-xs text-ink-3">{label}</p>
    <p className="text-xl font-medium tabular-nums">{value}</p>
  </div>
);
