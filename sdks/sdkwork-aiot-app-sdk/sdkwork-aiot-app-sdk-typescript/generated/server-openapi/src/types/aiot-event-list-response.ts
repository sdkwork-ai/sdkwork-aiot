import type { AiotEvent } from './aiot-event';
import type { PageInfo } from './page-info';

export interface AiotEventListResponse {
  code: 0;
  data: unknown & { items: AiotEvent[]; pageInfo: PageInfo; };
  /** Server-owned request correlation id. */
  traceId: string;
}
