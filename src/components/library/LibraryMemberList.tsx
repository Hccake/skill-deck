import { memo } from 'react';
import type { LibrarySkillSummary, SkillUpdateInfo } from '@/bindings';
import type { LibrarySkillMaintenanceResult } from '@/lib/libraries/update-progress';
import type { SkillUpdateDisplayStatus } from '@/stores/skills-utils';
import { LibraryCompactItem } from './LibraryCompactItem';
import { LibrarySkillCard } from './LibrarySkillCard';

interface LibraryMemberListProps {
  skills: readonly LibrarySkillSummary[];
  compact: boolean;
  selectedName: string | null;
  checks: Record<string, SkillUpdateInfo>;
  results: Record<string, LibrarySkillMaintenanceResult>;
  statuses: Record<string, SkillUpdateDisplayStatus>;
  busy: boolean;
  onOpen: (name: string) => void;
  onUpdate: (name: string) => void;
  onRemove: (name: string) => void;
}

export const LibraryMemberList = memo(function LibraryMemberList({
  skills, compact, selectedName, checks, results, statuses, busy, onOpen, onUpdate, onRemove,
}: LibraryMemberListProps) {
  if (compact) {
    return (
      <div>
        {skills.map(skill => (
          <LibraryCompactItem
            key={skill.name}
            skill={skill}
            isSelected={selectedName === skill.name}
            onClick={onOpen}
          />
        ))}
      </div>
    );
  }

  return (
    <div className="space-y-2">
      {skills.map(skill => (
        <LibrarySkillCard
          key={skill.name}
          skill={skill}
          check={checks[skill.name]}
          result={results[skill.name]}
          updateStatus={statuses[skill.name]}
          busy={busy}
          onClick={onOpen}
          onUpdate={onUpdate}
          onRemove={onRemove}
        />
      ))}
    </div>
  );
});
