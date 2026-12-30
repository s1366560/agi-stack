export function operationPath(id: string) {
  return '/operations/' + encodeURIComponent(id);
}

export function receiptPath(sessionId: string, operationId: string) {
  return operationPath(operationId) + '?session_id=' + encodeURIComponent(sessionId);
}
