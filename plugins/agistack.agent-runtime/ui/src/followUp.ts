import type { OperationReceipt } from '@agistack/plugin-contracts/generated/OperationReceipt';
import type { SendMessageRequest } from '@agistack/plugin-contracts/generated/SendMessageRequest';
import type { PluginUiSdk } from '@agistack/plugin-ui-sdk';
import { receiptPath } from './operationPath';

type Target = {session:string; created:number; turn:number};
export type Request = Target & {
  id:string; expires:number; text:string; attachments:string[]; preset:string|null;
  intent:'queue'|'rewrite'|'retry';
};
export type Result = 'accepted'|'rejected'|'unknown';

function result(request:Request, reply:OperationReceipt):Result {
  if (reply.operation_id !== request.id || reply.session_id !== request.session ||
      (reply.session_created_at_ms !== undefined && request.created !== reply.session_created_at_ms)) return 'unknown';
  if (reply.status==='rejected' || (reply.status==='failed' && !reply.message_id) ||
      (reply.status==='not_found' && Date.now()>=request.expires)) return 'rejected';
  if (['running','completed','awaiting_user','cancelled','failed'].includes(reply.status)) return 'accepted';
  return 'unknown';
}

export async function checkFollowUp(sdk:PluginUiSdk, request:Request):Promise<Result> {
  try {
    return result(request,await sdk.routes.fetch<OperationReceipt>(receiptPath(request.session,request.id)));
  } catch { return 'unknown'; }
}

export async function sendFollowUp(sdk:PluginUiSdk, request:Request, proofs:string[]=[], parent?:string):Promise<Result> {
  if (request.expires<=Date.now() || !request.created || !request.turn ||
      (request.intent==='queue' && !proofs.length && !parent)) return 'rejected';
  const params = new URLSearchParams({created:String(request.created),turn:String(request.turn),
    intent:request.intent,expires:String(request.expires)});
  if (proofs.length) params.set('approvals',proofs.join(','));
  if (parent) params.set('parent',parent);
  const body:SendMessageRequest = {
    operation_id:request.id, message:request.text, attachment_ids:request.attachments, preset_id:request.preset,
  };
  try {
    const path = '/sessions/'+encodeURIComponent(request.session)+'/follow-up?'+params;
    const reply = await sdk.routes.fetch<OperationReceipt>(path,{method:'POST',body:JSON.stringify(body)});
    return result(request,reply);
  } catch (error) {
    const status = (error as {status?:number})?.status;
    if (status && [400,401,403,404,409].includes(status)) return 'rejected';
    return checkFollowUp(sdk,request);
  }
}
