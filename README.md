# TUD - The Universal Database

TUD is to databases what a harness is for code. You give it data, you ask for data, you delete data without worrying about how it is stored. As far as the user is concerned there is no schema or maybe there isn't even a database, but, somehow, the data is saved and retrieved. Like the old ORMSs promised, no SQL knowledge required.

## How it works

TUD is a command line interface that stores the data in a generic blob record of a sqlite database. Then a separate process looks at the contents of each blob and builds tables from its contents. When the user asks for data TUD looks in the schema for it and returns a set (which can be empty). The user can further interrogate the set or absence thereof.

Backing this is an agentic loop that decides how the data is stored. This loop is resposible for answering user requests and keeping the data organized in the best way. It can be left to its own devices or it can have a kind of a skill that gives broad directions and hints on what the data is and how it could be organised.

## Commands

Start a database (the description is optional but useful):

```console
$ tud init 'This is a CRM/ERP database with employees, customers, orders, invoices, stock, etc'
Database CRM-ERP-hrume created
```
