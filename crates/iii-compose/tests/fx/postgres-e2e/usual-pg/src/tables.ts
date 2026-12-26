import type { Host, Table } from 'iii-sdk/fx'

export type Pg = Host<'pg', 5432>
export type Orders = Table<Pg, 'orders'>
export type Stock = Table<Pg, 'stock'>
export type Prices = Table<Pg, 'prices'>
export type Sales = Table<Pg, 'sales'>
export type Sessions = Table<Pg, 'sessions'>

export type Id = { id: string }
