import type { DeliverableDto } from '@agistack/deliverables-contracts/generated/DeliverableDto';
import type { DeliverablePage } from '@agistack/deliverables-contracts/generated/DeliverablePage';

export function resolveCard(reply: DeliverableDto | DeliverableDto[] | DeliverablePage, session:string, id:string) {
  const items=Array.isArray(reply) ? reply : reply && 'items' in reply ? reply.items : [reply];
  return items.find(item => item?.id === id && item.session_id === session && typeof item.content === 'string' &&
    typeof item.title === 'string' && typeof item.kind === 'string' &&
    (!item.attachment || (/^[\w-]{1,128}$/.test(item.attachment.id) && typeof item.attachment.filename === 'string')));
}

// A path alone is a mutable reference. Dispatch file formats only on snapshots.
export function viewer(item: DeliverableDto, filename?: string) {
  if (!filename) {
    switch (item.kind.toLowerCase()) {
      case 'markdown': case 'md': return 'markdown';
      case 'html': return 'html';
      case 'csv': return 'csv';
      default: return 'text';
    }
  }
  switch (filename.split('.').pop()?.toLowerCase()) {
    case 'docx': case 'pptx': return 'office';
    case 'pdf': return 'pdf';
    case 'xlsx': return 'xlsx';
    case 'csv': return 'csv';
    case 'htm': case 'html': return 'html';
    case 'md': case 'markdown': return 'markdown';
    case 'png': case 'jpg': case 'jpeg': case 'gif': case 'webp': case 'avif': return 'image';
    case 'json': case 'txt': case 'log': case 'xml': case 'rs': case 'js': case 'ts':
    case 'py': case 'css': case 'go': case 'yaml': case 'toml': case 'sql': case 'diff': return 'text';
    default: return 'download';
  }
}
