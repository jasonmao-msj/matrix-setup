<template><svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 96 96" role="img" aria-label="Token Matrix logo">
  <title>Token Matrix</title>
  <defs>
    <mask id="tm-rk03-hole">
      <rect width="96" height="96" fill="#fff" />
      <circle cx="48" cy="48" r="14" fill="#000" />
    </mask>
    <path id="tm-rk03-seg" d="M48 16 A32 32 0 0 1 76 41" />
  </defs>
  <g fill="none" stroke="currentColor" stroke-linecap="round" stroke-width="15" mask="url(#tm-rk03-hole)">
    <use href="#tm-rk03-seg" />
    <use href="#tm-rk03-seg" transform="rotate(120 48 48)" />
    <use href="#tm-rk03-seg" transform="rotate(240 48 48)" />
  </g>
</svg>
</template>
