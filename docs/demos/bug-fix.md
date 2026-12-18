https://github.com/user-attachments/assets/78cf2320-3ddf-4100-bac8-b3bee989dcb3

# Reproducing and fixing a double charge

Checkout times out after the card has been charged, retries, and charges it again. You can cover the fix with a mock,
but the failure involves an API, a Temporal worker, and a payment processor, so you also want to see it happen with
those running.

Claude gets the bug report and the name of an environment. It reads the CLI's built-in guidance, starts the services
with `service up beta`, and posts an order. The order comes back with two attempts and two charges. The retry was
generating a new payment key each time, which left the processor no way to spot the duplicate. Claude changes it to one
key per order, adds a regression test, and posts another order: two attempts, one charge.

The prompt doesn't include any Winter commands. Claude runs `winter workspace context`, which prints guidance written
for agents, then `env list` to find `beta`, and gets the port to call from `service status`. From there it's working
with `curl` and a test runner, which it already knows.

`beta` has its own checkout, payments, and storefront services, so Claude can start them and send them bad requests
while other agents work in other environments. When you review the fix, you have the API responses from before and after
to go with the diff.
