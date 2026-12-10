export type OrderId = string & { readonly brand: 'OrderId' }

export type CreateOrder = { id: OrderId; sku: string; qty: number; address: string }

export interface Order {
  id: OrderId
  sku: string
  qty: number
  total: number
}
