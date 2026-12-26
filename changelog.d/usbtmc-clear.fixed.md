- Instruments on USB (`usbtmc://`) no longer stay silent after a query they did not answer: the server now clears the
  connection, as the USBTMC standard describes, before it goes on. Seen on a Rigol DHO914.
