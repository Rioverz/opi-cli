`opi semihosting` prints the firmware's semihosting console text, and `opi session attach --semihosting` turns the
console on; only a firmware success exit gives exit 0, a firmware error exit gives exit 12 `firmware_failed`, and an
end before the firmware exits gives 10, 9 or 3.
