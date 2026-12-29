// Orders in MySQL, and their messages in RabbitMQ. The pool opens a connection when it needs one;
// the connection to RabbitMQ is open before the first case.
import amqp from 'amqplib'
import type { Connect, Fx, Host } from 'iii-sdk/fx'
import mysql from 'mysql2/promise'

type Mysql = Host<'mysql', 3306>
type Rabbit = Host<'rabbit', 5672>

const login = { user: 'root', password: 'test', database: 'shop' }
// TLS, with the certificate that the image makes: for the check the bytes are as each other one.
const orders = mysql.createPool({ host: 'mysql', port: 3306, ...login, ssl: { rejectUnauthorized: false } })
await orders.query('CREATE TABLE orders (id VARCHAR(20) PRIMARY KEY, item TEXT)') satisfies Fx<Connect<Mysql>>
const broker = await amqp.connect(process.env.RABBIT_URL!) satisfies Fx<Connect<Rabbit>>
const messages = await broker.createConfirmChannel()
await messages.assertQueue('sent')

export async function add({ id, item }: { id: string; item: string }) {
  await orders.execute('INSERT INTO orders VALUES (?, ?)', [id, item]) satisfies Fx<Connect<Mysql>>
  return { id }
}

/** `down`: the database does not answer. */
export async function find({ id }: { id: string }) {
  try {
    const [rows] = await orders.execute('SELECT item FROM orders WHERE id = ?', [id]) satisfies Fx<Connect<Mysql>>
    return { rows }
  } catch (error) {
    return { down: (error as { code: string }).code }
  }
}

export async function send({ id }: { id: string }) {
  messages.sendToQueue('sent', Buffer.from(id))
  await messages.waitForConfirms() satisfies Fx<Connect<Rabbit>>
  return { id }
}

export async function take() {
  const message = await messages.get('sent', { noAck: true }) satisfies Fx<Connect<Rabbit>>
  return { id: String((message as { content: Buffer }).content) }
}

/** Nothing of a service. */
export async function price({ count }: { count: number }) {
  return { price: count * 3 }
}
