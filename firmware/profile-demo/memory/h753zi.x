/* STM32H753ZI: 2 MB flash; DTCM RAM (always clocked) for data and stack. */
MEMORY
{
  FLASH : ORIGIN = 0x08000000, LENGTH = 2048K
  RAM   : ORIGIN = 0x20000000, LENGTH = 128K
}
